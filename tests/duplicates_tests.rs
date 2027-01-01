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

//! `find_duplicates` end to end, against real Gramps Web. The matching rules themselves are
//! unit-tested in `src/tools/duplicates/matching.rs`; these tests check that the tool reads
//! what it needs from the query endpoints and reports it the way the rules say.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use std::collections::HashMap;

use common::TestFixture;
use gramps_web_mcp_rs::tools::duplicates;
use mcp::{expect_error_text, expect_ok, McpHarness};
use serde_json::{json, Value};

const FEMALE: i64 = 0;
const MALE: i64 = 1;

/// A tree built in memory and sent in one `POST /api/objects/`, instead of several requests
/// per person (person, birth event, link, family).
#[derive(Default)]
struct Seed {
    objects: Vec<Value>,
    index: HashMap<String, usize>,
}

impl Seed {
    fn add(&mut self, class: &str, mut object: Value) -> String {
        let handle = format!("{:032x}", 0xd0_0000_u64 + self.objects.len() as u64);
        object["_class"] = json!(class);
        object["handle"] = json!(handle);
        self.index.insert(handle.clone(), self.objects.len());
        self.objects.push(object);
        handle
    }

    fn event(&mut self, kind: &str, date: Value, place: Option<&str>) -> Value {
        let mut event = json!({"type": {"_class": "EventType", "string": kind}, "date": date});
        if let Some(place) = place {
            event["place"] = json!(place);
        }
        let handle = self.add("Event", event);
        json!({
            "_class": "EventRef",
            "ref": handle,
            "role": {"_class": "EventRoleType", "string": "Primary"},
        })
    }

    /// A person, with a birth event when `birth` is given (see [`on`] and [`estimated`]).
    fn person(
        &mut self,
        first_name: &str,
        surname: &str,
        gender: i64,
        birth: Option<Value>,
    ) -> String {
        let mut person = json!({"gender": gender, "primary_name": name(first_name, surname)});
        if let Some(date) = birth {
            person["event_ref_list"] = json!([self.event("Birth", date, None)]);
            person["birth_ref_index"] = json!(0);
        }
        self.add("Person", person)
    }

    fn family(&mut self, father: Option<&str>, mother: Option<&str>, children: &[&str]) -> String {
        let child_refs: Vec<Value> = children
            .iter()
            .map(|child| json!({"_class": "ChildRef", "ref": child}))
            .collect();
        let mut family = json!({"child_ref_list": child_refs});
        for (key, partner) in [("father_handle", father), ("mother_handle", mother)] {
            if let Some(partner) = partner {
                family[key] = json!(partner);
            }
        }
        let handle = self.add("Family", family);
        for partner in [father, mother].into_iter().flatten() {
            self.link(partner, "family_list", &handle);
        }
        for child in children {
            self.link(child, "parent_family_list", &handle);
        }
        handle
    }

    fn link(&mut self, person: &str, list: &str, family: &str) {
        let person = &mut self.objects[self.index[person]];
        match person[list].as_array_mut() {
            Some(families) => families.push(json!(family)),
            None => person[list] = json!([family]),
        }
    }

    fn set(&mut self, handle: &str, key: &str, value: Value) {
        self.objects[self.index[handle]][key] = value;
    }

    /// Gramps Web takes 20 ms per object here, more on a busy machine, and its worker gives
    /// up after 30 s: hence several requests for a large tree.
    const OBJECTS_PER_REQUEST: usize = 250;

    async fn post(self, fixture: &TestFixture) {
        for chunk in self.objects.chunks(Self::OBJECTS_PER_REQUEST) {
            let _: Value = fixture
                .client
                .post("/api/objects/", &chunk)
                .await
                .expect("POST /api/objects/ should create the seed tree");
        }
    }
}

fn name(first_name: &str, surname: &str) -> Value {
    json!({
        "_class": "Name",
        "first_name": first_name,
        "surname_list": [{"_class": "Surname", "surname": surname}],
    })
}

/// A plain date; 0 for an unknown day or month.
fn on(day: i32, month: i32, year: i32) -> Value {
    json!({"_class": "Date", "dateval": [day, month, year, false]})
}

/// A year marked "estimated", as computed from an age in a record.
fn estimated(year: i32) -> Value {
    json!({"_class": "Date", "dateval": [0, 0, year, false], "quality": 1})
}

async fn connect(fixture: &TestFixture) -> McpHarness {
    McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await
}

async fn find(harness: &McpHarness, arguments: Value) -> Value {
    let found = expect_ok(harness.call("find_duplicates", arguments).await);
    assert_eq!(found["complete"], true, "got: {found}");
    assert!(
        found["note"]
            .as_str()
            .is_some_and(|n| n.contains("never proof")),
        "every answer must say it is a hint, got: {found}"
    );
    found
}

fn capped_at(max_people: usize) -> duplicates::Limits {
    duplicates::Limits {
        max_people,
        ..Default::default()
    }
}

fn names(found: &Value, list: &str) -> Vec<String> {
    found[list]
        .as_array()
        .expect("the answer should list its matches")
        .iter()
        .map(|c| c["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn reasons(entry: &Value) -> Vec<&str> {
    entry["reasons"]
        .as_array()
        .expect("a match should come with its reasons")
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

#[tokio::test]
async fn spelling_variants_of_a_surname_are_found() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let lambertain = seed.person("Pierre", "Lambertain", MALE, None);
    seed.person("Anna", "Quessler", FEMALE, None);
    seed.person("Louis", "Dorvall", MALE, None);
    seed.person("Élise", "d'Aubrécourt", FEMALE, None);
    // Same first names, unrelated surnames: must stay out.
    seed.person("Pierre", "Vaubrel", MALE, None);
    seed.person("Anna", "Tissandol", FEMALE, None);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    let found = find(
        &harness,
        json!({"surname": "Lambertin", "first_name": "Pierre"}),
    )
    .await;
    assert_eq!(found["mode"], "candidate");
    assert_eq!(found["people_compared"], 6);
    assert_eq!(names(&found, "candidates"), ["Pierre Lambertain"]);
    let candidate = &found["candidates"][0];
    assert_eq!(candidate["handle"], lambertain.as_str());
    assert!(
        candidate["gramps_id"]
            .as_str()
            .is_some_and(|id| id.starts_with('I')),
        "got: {candidate}"
    );
    assert_eq!(
        reasons(candidate),
        [
            "surname sounds the same (Lambertin / Lambertain)",
            "same first name"
        ]
    );

    let found = find(
        &harness,
        json!({"surname": "Kessler", "first_name": "Anna"}),
    )
    .await;
    assert_eq!(names(&found, "candidates"), ["Anna Quessler"]);
    assert_eq!(
        reasons(&found["candidates"][0])[0],
        "surname sounds the same (Kessler / Quessler)"
    );

    let found = find(
        &harness,
        json!({"surname": "Dorval", "first_name": "Louis"}),
    )
    .await;
    assert_eq!(names(&found, "candidates"), ["Louis Dorvall"]);
    assert_eq!(
        reasons(&found["candidates"][0])[0],
        "surname differs only by a doubled letter (Dorval / Dorvall)"
    );

    // Accents, case, the particle and the apostrophe are all ignored.
    let found = find(
        &harness,
        json!({"surname": "AUBRECOURT", "first_name": "elise"}),
    )
    .await;
    assert_eq!(names(&found, "candidates"), ["Élise d'Aubrécourt"]);
    assert_eq!(
        reasons(&found["candidates"][0]),
        ["same surname", "same first name"]
    );

    let found = find(
        &harness,
        json!({"surname": "Garzola", "first_name": "Pierre"}),
    )
    .await;
    assert_eq!(found["candidates"], json!([]));
}

#[tokio::test]
async fn an_estimated_birth_is_found_from_an_exact_date() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    seed.person("Joseph", "Lambertin", MALE, Some(estimated(1849)));
    seed.person("Jean Joseph", "Lambertin", MALE, Some(on(12, 2, 1851)));
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    let found = find(
        &harness,
        json!({
            "surname": "Lambertin",
            "first_name": "Jean Joseph",
            "gender": 1,
            "birth": "1851-05-03",
        }),
    )
    .await;

    let candidates = found["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "got: {found}");
    assert_eq!(candidates[0]["birth"], "estimated 1849");
    assert_eq!(
        reasons(&candidates[0]),
        [
            "same surname",
            "first name Joseph is one of Jean Joseph",
            "birth estimated 1849, record says 3 May 1851 (within 5 years)"
        ]
    );
    // Same names and same year, but another exact day: listed, far below.
    assert_eq!(candidates[1]["birth"], "12 February 1851");
    assert!(
        reasons(&candidates[1]).contains(
            &"birth 12 February 1851, record says 3 May 1851 (two exact dates that differ)"
        ),
        "got: {found}"
    );
    let score = |c: &Value| c["score"].as_i64().unwrap();
    assert!(
        score(&candidates[0]) >= score(&candidates[1]) + 40,
        "got: {found}"
    );

    // A tolerance of one year turns the estimate into a point against the match.
    let found = find(
        &harness,
        json!({
            "surname": "Lambertin",
            "first_name": "Jean Joseph",
            "birth": "1851-05-03",
            "tolerance_years": 1,
        }),
    )
    .await;
    assert!(
        reasons(&found["candidates"][0])
            .contains(&"birth estimated 1849, record says 3 May 1851 (2 years apart)"),
        "got: {found}"
    );
}

#[tokio::test]
async fn father_and_son_of_the_same_name_rank_low() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let father = seed.person("Pierre", "Dorval", MALE, Some(on(0, 0, 1820)));
    let duplicate = seed.person("Pierre", "Dorvall", MALE, Some(estimated(1851)));
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    // The son, born 1850, is about to be created.
    let son = json!({"surname": "Dorval", "first_name": "Pierre", "gender": 1, "birth": "1850"});
    let found = find(&harness, son.clone()).await;
    let candidates = found["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "got: {found}");
    assert_eq!(candidates[0]["handle"], duplicate.as_str());
    assert_eq!(candidates[1]["handle"], father.as_str());
    assert!(
        candidates[1]["score"].as_i64().unwrap() < 40,
        "the father must rank low, got: {found}"
    );
    assert!(
        reasons(&candidates[1]).contains(&"birth 1820, record says 1850 (30 years apart)"),
        "got: {found}"
    );
    assert!(
        candidates[0]["score"].as_i64().unwrap() >= 80,
        "got: {found}"
    );

    // Named as the father, he cannot be the son: he is left out altogether.
    let mut with_father = son;
    with_father["father"] = json!(father);
    let found = find(&harness, with_father).await;
    assert_eq!(names(&found, "candidates"), ["Pierre Dorvall"]);
}

#[tokio::test]
async fn matching_parents_and_spouse_lift_a_candidate() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let paul = seed.person("Paul", "Kessler", MALE, None);
    let anne = seed.person("Anne", "Tissandol", FEMALE, None);
    let husband = seed.person("Jean", "Dorval", MALE, None);
    let marie = seed.person("Marie", "Kessler", FEMALE, Some(on(0, 0, 1830)));
    seed.family(Some(&paul), Some(&anne), &[&marie]);
    seed.family(Some(&husband), Some(&marie), &[]);
    // A namesake with other parents and no husband.
    let other_father = seed.person("Louis", "Kessler", MALE, None);
    let other_mother = seed.person("Rose", "Vaubrel", FEMALE, None);
    let namesake = seed.person("Marie", "Kessler", FEMALE, Some(on(0, 0, 1831)));
    seed.family(Some(&other_father), Some(&other_mother), &[&namesake]);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    // Without relatives the namesake, born the very year of the record, comes first.
    let record = json!({"surname": "Kessler", "first_name": "Marie", "birth": "1831"});
    let found = find(&harness, record.clone()).await;
    assert_eq!(found["candidates"][0]["handle"], namesake.as_str());
    assert_eq!(found["candidates"][1]["handle"], marie.as_str());

    // The record also names her mother and her husband (by Gramps ID).
    let husband_id = found["candidates"][1]["spouses"][0]["gramps_id"]
        .as_str()
        .expect("the spouse should be listed with a Gramps ID")
        .to_string();
    let mut with_relatives = record;
    with_relatives["mother"] = json!("Anne Tissandol");
    with_relatives["spouse"] = json!(husband_id);
    let found = find(&harness, with_relatives).await;

    let first = &found["candidates"][0];
    assert_eq!(first["handle"], marie.as_str());
    let why = reasons(first);
    assert!(
        why.contains(&"mother's name matches (Anne Tissandol)"),
        "got: {found}"
    );
    assert!(why.contains(&"same spouse (Jean Dorval)"), "got: {found}");
    assert_eq!(
        first["parents"],
        json!([
            {"handle": paul, "gramps_id": first["parents"][0]["gramps_id"], "name": "Paul Kessler", "role": "father"},
            {"handle": anne, "gramps_id": first["parents"][1]["gramps_id"], "name": "Anne Tissandol", "role": "mother"},
        ])
    );
    assert_eq!(first["spouses"][0]["handle"], husband.as_str());

    let second = &found["candidates"][1];
    assert_eq!(second["handle"], namesake.as_str());
    assert!(
        reasons(second).contains(&"mother differs (Rose Vaubrel)"),
        "got: {found}"
    );
    // The spouse given by ID is not a candidate for a woman of another name anyway, and the
    // parents never are.
    assert_eq!(found["candidates"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn alternate_names_and_places_are_compared() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let place = seed.add(
        "Place",
        json!({"name": {"_class": "PlaceName", "value": "Saint-Aubret"}}),
    );
    let widow = seed.person("Rose", "Vaubrel", FEMALE, None);
    let birth = seed.event("Birth", on(0, 0, 1802), Some(&place));
    seed.set(&widow, "event_ref_list", json!([birth]));
    seed.set(&widow, "birth_ref_index", json!(0));
    let mut married = name("Rose", "Tissandol");
    married["type"] = json!({"_class": "NameType", "string": "Married Name"});
    seed.set(&widow, "alternate_names", json!([married]));
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    let found = find(
        &harness,
        json!({"surname": "Tissandol", "first_name": "Rose", "place": "saint aubret"}),
    )
    .await;
    let candidate = &found["candidates"][0];
    assert_eq!(candidate["name"], "Rose Vaubrel");
    assert_eq!(candidate["alternate_names"], json!(["Rose Tissandol"]));
    assert_eq!(candidate["birth_place"], "Saint-Aubret");
    assert_eq!(
        reasons(candidate),
        [
            "matched on the alternate name Rose Tissandol",
            "same surname",
            "same first name",
            "birth place matches (Saint-Aubret)"
        ]
    );
}

#[tokio::test]
async fn a_couple_entered_twice_under_two_spellings_is_found() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let pierre = seed.person("Pierre", "Lambertin", MALE, None);
    let marie = seed.person("Marie", "Kessler", FEMALE, None);
    let child = seed.person("Louis", "Lambertin", MALE, None);
    let first = seed.family(Some(&pierre), Some(&marie), &[&child]);
    let pierre_again = seed.person("Pierre", "Lambertain", MALE, None);
    let marie_again = seed.person("Marie", "Quessler", FEMALE, None);
    let second = seed.family(Some(&pierre_again), Some(&marie_again), &[]);
    // The same man with another wife, and an unrelated couple: neither is this couple.
    let other_wife = seed.person("Jeanne", "Vaubrel", FEMALE, None);
    seed.family(Some(&pierre), Some(&other_wife), &[]);
    let stranger = seed.person("Paul", "Tissandol", MALE, None);
    seed.family(Some(&stranger), Some(&marie_again), &[]);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    // By name: both entries, the exact spelling first.
    let found = find(
        &harness,
        json!({"mode": "couple", "father": "Pierre Lambertin", "mother": "Kessler, Marie"}),
    )
    .await;
    assert_eq!(found["mode"], "couple");
    assert_eq!(found["people_compared"], 7);
    let families = found["families"].as_array().unwrap();
    assert_eq!(families.len(), 2, "got: {found}");
    assert_eq!(families[0]["handle"], first.as_str());
    assert_eq!(families[0]["children"], 1);
    assert_eq!(families[0]["father"]["name"], "Pierre Lambertin");
    assert_eq!(families[0]["mother"]["handle"], marie.as_str());
    assert_eq!(families[1]["handle"], second.as_str());
    assert!(
        families[1]["gramps_id"]
            .as_str()
            .is_some_and(|id| id.starts_with('F')),
        "got: {found}"
    );
    assert_eq!(
        reasons(&families[1]),
        [
            "father: surname sounds the same (Lambertin / Lambertain)",
            "father: same first name",
            "mother: surname sounds the same (Kessler / Quessler)",
            "mother: same first name",
        ]
    );

    // By handle: the family that joins these two people, then the one joining namesakes.
    let found = find(
        &harness,
        json!({"mode": "couple", "father": pierre, "mother": marie}),
    )
    .await;
    let families = found["families"].as_array().unwrap();
    assert_eq!(families.len(), 2, "got: {found}");
    assert_eq!(families[0]["handle"], first.as_str());
    assert_eq!(families[0]["score"], 100);
    assert_eq!(
        reasons(&families[0]),
        ["father is the same person", "mother is the same person"]
    );
    assert_eq!(families[1]["handle"], second.as_str());

    // Each partner is compared on their own side: swapped, the couple is not found.
    let found = find(
        &harness,
        json!({"mode": "couple", "father": "Marie Kessler", "mother": "Pierre Lambertin"}),
    )
    .await;
    assert_eq!(found["families"], json!([]));
}

#[tokio::test]
async fn a_reached_cap_is_reported_not_passed_off_as_no_duplicate() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    for first_name in ["Anna", "Louis", "Paul", "Rose", "Jean"] {
        seed.person(first_name, "Kessler", MALE, None);
    }
    seed.post(&fixture).await;

    let request = || duplicates::Request {
        surname: Some("Kessler".to_string()),
        first_name: Some("Jean".to_string()),
        ..Default::default()
    };
    let capped = duplicates::find_duplicates_within(&fixture.client, request(), capped_at(3))
        .await
        .expect("a capped scan is still an answer");
    assert_eq!(capped["people_compared"], 3);
    assert_eq!(capped["complete"], false);
    assert!(
        capped["warning"]
            .as_str()
            .is_some_and(|w| w.contains("first 3 people") && w.contains("cannot rule one out")),
        "got: {capped}"
    );

    // A cap that is exactly the size of the tree is not a reached cap.
    let exact = duplicates::find_duplicates_within(&fixture.client, request(), capped_at(5))
        .await
        .expect("the scan should succeed");
    assert_eq!(exact["people_compared"], 5);
    assert_eq!(exact["complete"], true);
    assert_eq!(exact["warning"], Value::Null);
    assert_eq!(names(&exact, "candidates"), ["Jean Kessler"]);

    // Past the cap, a relative given by Gramps ID is still looked up, not read as a name.
    let all = expect_ok(
        connect(&fixture)
            .await
            .call(
                "query_object",
                json!({"object_type": "person", "select": ["handle", "gramps_id"], "limit": 10}),
            )
            .await,
    );
    let last = all["items"].as_array().unwrap().last().unwrap().clone();
    let couple = duplicates::Request {
        couple: true,
        father: Some(last["gramps_id"].as_str().unwrap().to_string()),
        mother: Some("Rose Kessler".to_string()),
        ..Default::default()
    };
    let capped = duplicates::find_duplicates_within(&fixture.client, couple, capped_at(2))
        .await
        .expect("a Gramps ID past the cap should resolve");
    assert_eq!(capped["complete"], false);
    assert_eq!(capped["families"], json!([]));

    // One that names nobody is still an error there, not a surname.
    let couple = duplicates::Request {
        couple: true,
        father: Some("I0999".to_string()),
        mother: Some("Rose Kessler".to_string()),
        ..Default::default()
    };
    let error = duplicates::find_duplicates_within(&fixture.client, couple, capped_at(2))
        .await
        .expect_err("an unknown Gramps ID must not be read as a name");
    assert!(
        error
            .to_string()
            .contains("`father`: no person with handle or Gramps ID \"I0999\""),
        "got: {error}"
    );
}

/// The scan reads the tree a page at a time: every page size must see the same people.
#[tokio::test]
async fn people_are_read_page_after_page() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    for first_name in ["Anna", "Louis", "Paul", "Rose", "Jean"] {
        seed.person(first_name, "Kessler", MALE, None);
    }
    seed.post(&fixture).await;
    let request = || duplicates::Request {
        surname: Some("Kessler".to_string()),
        ..Default::default()
    };
    let everyone = [
        "Anna Kessler",
        "Louis Kessler",
        "Paul Kessler",
        "Rose Kessler",
        "Jean Kessler",
    ];

    // Three pages, one page that ends on the last person, and five pages of one.
    for page_size in [2, 5, 1, 1000] {
        let limits = duplicates::Limits {
            page_size,
            ..Default::default()
        };
        let found = duplicates::find_duplicates_within(&fixture.client, request(), limits)
            .await
            .expect("the scan should succeed");
        assert_eq!(
            found["people_compared"], 5,
            "page size {page_size}: {found}"
        );
        assert_eq!(found["complete"], true, "page size {page_size}: {found}");
        let mut listed = names(&found, "candidates");
        listed.sort();
        let mut expected = everyone.map(String::from).to_vec();
        expected.sort();
        assert_eq!(listed, expected, "page size {page_size}");
    }

    // The cap falls on a page boundary with one person left: incomplete.
    let limits = duplicates::Limits {
        max_people: 4,
        page_size: 2,
        ..Default::default()
    };
    let found = duplicates::find_duplicates_within(&fixture.client, request(), limits)
        .await
        .expect("a capped scan is still an answer");
    assert_eq!(found["people_compared"], 4);
    assert_eq!(found["complete"], false);

    // The cap is not a multiple of the page size: the last page is cut to fit.
    let limits = duplicates::Limits {
        max_people: 3,
        page_size: 2,
        ..Default::default()
    };
    let found = duplicates::find_duplicates_within(&fixture.client, request(), limits)
        .await
        .expect("a capped scan is still an answer");
    assert_eq!(found["people_compared"], 3);
    assert_eq!(found["complete"], false);
}

#[tokio::test]
async fn a_cut_list_says_how_many_matched() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let mut husbands = Vec::new();
    for _ in 0..12 {
        husbands.push(seed.person("Jean", "Vaubrel", MALE, None));
    }
    let wife = seed.person("Rose", "Tissandol", FEMALE, None);
    for husband in &husbands[..3] {
        seed.family(Some(husband), Some(&wife), &[]);
    }
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    let found = find(
        &harness,
        json!({"surname": "Vaubrel", "first_name": "Jean"}),
    )
    .await;
    assert_eq!(found["candidates"].as_array().unwrap().len(), 10);
    assert_eq!(found["matches"], 12);
    assert!(
        found["truncated"]
            .as_str()
            .is_some_and(|t| t.starts_with("12 people matched; only the 10 best are listed")),
        "got: {found}"
    );

    let found = find(
        &harness,
        json!({"surname": "Vaubrel", "first_name": "Jean", "limit": 50}),
    )
    .await;
    assert_eq!(found["candidates"].as_array().unwrap().len(), 12);
    assert_eq!(found["matches"], 12);
    assert_eq!(found["truncated"], Value::Null);

    let found = find(
        &harness,
        json!({"mode": "couple", "father": "Jean Vaubrel", "mother": "Rose Tissandol", "limit": 2}),
    )
    .await;
    assert_eq!(found["families"].as_array().unwrap().len(), 2);
    assert_eq!(found["matches"], 3);
    assert!(
        found["truncated"]
            .as_str()
            .is_some_and(|t| t.starts_with("3 families matched; only the 2 best are listed")),
        "got: {found}"
    );

    // With a spouse to compare, only a shortlist is compared with her: the answer says so.
    let request = duplicates::Request {
        surname: Some("Vaubrel".to_string()),
        first_name: Some("Jean".to_string()),
        spouse: Some("Rose Tissandol".to_string()),
        limit: Some(2),
        ..Default::default()
    };
    let limits = duplicates::Limits {
        shortlist: 4,
        ..Default::default()
    };
    let found = duplicates::find_duplicates_within(&fixture.client, request, limits)
        .await
        .expect("the scan should succeed");
    assert!(
        found["shortlist_warning"]
            .as_str()
            .is_some_and(|w| w.starts_with("12 people match by name; only the 4 best")),
        "got: {found}"
    );
    assert_eq!(found["matches"], 4);
    assert_eq!(found["candidates"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_handle_or_gramps_id_that_names_nobody_is_an_error() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let father = seed.person("Paul", "Dorval", MALE, None);
    let son = seed.person("Pierre", "Dorval", MALE, None);
    let mother = seed.person("Anne", "Tissandol", FEMALE, None);
    seed.family(Some(&father), Some(&mother), &[&son]);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    // The right man, found through his real father.
    let found = find(
        &harness,
        json!({"surname": "Dorval", "first_name": "Pierre", "father": father}),
    )
    .await;
    assert_eq!(found["candidates"][0]["handle"], son.as_str());
    assert_eq!(found["candidates"][0]["score"], 100);

    // A Gramps ID that does not exist must not turn into "father differs".
    let error = expect_error_text(
        harness
            .call(
                "find_duplicates",
                json!({"surname": "Dorval", "first_name": "Pierre", "father": "I9999"}),
            )
            .await,
    );
    assert!(
        error.contains("`father`: no person with handle or Gramps ID \"I9999\""),
        "got: {error}"
    );

    // Nor into an empty list of families.
    for (father, mother, role, id) in [
        (father.as_str(), "I0999", "mother", "I0999"),
        (
            "d0000000000000000000000000ffffff",
            mother.as_str(),
            "father",
            "d0000000000000000000000000ffffff",
        ),
    ] {
        let error = expect_error_text(
            harness
                .call(
                    "find_duplicates",
                    json!({"mode": "couple", "father": father, "mother": mother}),
                )
                .await,
        );
        assert!(
            error.contains(&format!(
                "`{role}`: no person with handle or Gramps ID {id:?}"
            )),
            "got: {error}"
        );
        assert!(error.contains("Nothing was compared"), "got: {error}");
    }
}

#[tokio::test]
async fn first_names_match_in_another_spelling_and_say_so_when_they_do_not() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let maria = seed.person("Maria", "Kerdoncuff", FEMALE, Some(on(7, 8, 1820)));
    let father = seed.person("Paul", "Dorval", MALE, None);
    let mother = seed.person("Anne", "Tissandol", FEMALE, None);
    let hendrik = seed.person("Hendrik", "Dorval", MALE, Some(on(3, 5, 1851)));
    let sister = seed.person("Jeanne", "Dorval", FEMALE, None);
    seed.family(Some(&father), Some(&mother), &[&hendrik, &sister]);
    seed.person("Jean-Baptiste", "Vaubrel", MALE, None);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    // A Latin form in the tree, the vernacular one in the record.
    let found = find(
        &harness,
        json!({"surname": "Kerdoncuff", "first_name": "Marie", "gender": 0, "birth": "1820-08-07"}),
    )
    .await;
    let candidate = &found["candidates"][0];
    assert_eq!(candidate["handle"], maria.as_str());
    assert_eq!(candidate["score"], 90);
    assert_eq!(
        reasons(candidate)[1],
        "first name is a close variant (Marie / Maria)"
    );

    // A written abbreviation.
    let found = find(&harness, json!({"surname": "Vaubrel", "first_name": "JB"})).await;
    assert_eq!(names(&found, "candidates"), ["Jean-Baptiste Vaubrel"]);
    assert_eq!(
        reasons(&found["candidates"][0])[1],
        "first name abbreviated (JB / Jean-Baptiste)"
    );

    // A translated first name is not recognised: nobody is listed, but the answer says
    // that people of that surname were left out, and how to see them.
    let henri = json!({"surname": "Dorval", "first_name": "Henri", "gender": 1});
    let found = find(&harness, henri.clone()).await;
    assert_eq!(found["candidates"], json!([]));
    assert_eq!(found["matches"], 0);
    assert_eq!(found["same_surname_other_first_name"], 3);
    assert!(
        found["hint"]
            .as_str()
            .is_some_and(|h| h.contains("call again without `first_name`")),
        "got: {found}"
    );

    // With the same exact birth date he is listed, the difference spelled out.
    let mut dated = henri.clone();
    dated["birth"] = json!("1851-05-03");
    let found = find(&harness, dated).await;
    assert_eq!(names(&found, "candidates"), ["Hendrik Dorval"]);
    assert_eq!(found["candidates"][0]["handle"], hendrik.as_str());
    assert_eq!(found["candidates"][0]["score"], 40 - 25 + 3 + 25);
    assert_eq!(
        reasons(&found["candidates"][0])[1],
        "first names differ (Henri / Hendrik)"
    );
    assert_eq!(found["same_surname_other_first_name"], 2);

    // With his parents he is listed too, capped: a brother would look the same. His sister
    // is not (the gender differs), nor is his father.
    let mut with_parents = henri;
    with_parents["father"] = json!("Paul Dorval");
    with_parents["mother"] = json!("Anne Tissandol");
    let found = find(&harness, with_parents).await;
    assert_eq!(names(&found, "candidates"), ["Hendrik Dorval"]);
    assert_eq!(found["candidates"][0]["score"], 50);
    assert_eq!(found["same_surname_other_first_name"], 2);

    // Without a first name, everyone of that surname is listed.
    let found = find(&harness, json!({"surname": "Dorval"})).await;
    assert_eq!(found["matches"], 3);
    assert_eq!(found["same_surname_other_first_name"], Value::Null);
}

#[tokio::test]
async fn a_person_without_a_surname_is_found_by_first_name_and_spouse() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let gaspard = seed.person("Gaspard", "Nivolet", MALE, None);
    let perrine = seed.person("Perrine", "", FEMALE, None);
    let family = seed.family(Some(&gaspard), Some(&perrine), &[]);
    // Another woman of that first name, married elsewhere.
    let other_husband = seed.person("Louis", "Vaubrel", MALE, None);
    let other_perrine = seed.person("Perrine", "", FEMALE, None);
    seed.family(Some(&other_husband), Some(&other_perrine), &[]);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    // The record gives her a surname the tree does not have.
    let found = find(
        &harness,
        json!({"surname": "Chabrol", "first_name": "Perrine", "spouse": "Gaspard Nivolet"}),
    )
    .await;
    let candidates = found["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "got: {found}");
    assert_eq!(candidates[0]["handle"], perrine.as_str());
    assert_eq!(candidates[0]["score"], 30 + 25);
    assert_eq!(
        reasons(&candidates[0]),
        [
            "no surname in the tree",
            "same first name",
            "spouse's name matches (Gaspard Nivolet)"
        ]
    );
    assert_eq!(candidates[1]["handle"], other_perrine.as_str());
    assert_eq!(candidates[1]["score"], 30);

    // Her husband is found with her as a spouse, whatever surname the record gives her.
    for spouse in ["Perrine Chabrol", "Perrine"] {
        let found = find(
            &harness,
            json!({"surname": "Nivolet", "first_name": "Gaspard", "spouse": spouse}),
        )
        .await;
        assert_eq!(found["candidates"][0]["handle"], gaspard.as_str());
        assert_eq!(
            reasons(&found["candidates"][0])[2],
            "spouse's first name matches (Perrine); the rest of the name could not be compared",
            "spouse {spouse:?}: {found}"
        );
    }

    // The couple is found as well, with or without a surname for her.
    for mother in ["Perrine Chabrol", "Perrine"] {
        let found = find(
            &harness,
            json!({"mode": "couple", "father": "Gaspard Nivolet", "mother": mother}),
        )
        .await;
        let families = found["families"].as_array().unwrap();
        assert_eq!(families.len(), 1, "mother {mother:?}: {found}");
        assert_eq!(families[0]["handle"], family.as_str());
        assert_eq!(families[0]["score"], (70 + 30) / 2);
    }
}

#[tokio::test]
async fn a_married_name_without_a_first_name_is_read_with_the_primary_one() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let ursule = seed.person("Ursule", "Pralong", FEMALE, None);
    let mut married = name("", "Vernay");
    married["type"] = json!({"_class": "NameType", "string": "Married Name"});
    seed.set(&ursule, "alternate_names", json!([married]));
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;

    let found = find(
        &harness,
        json!({"surname": "Vernay", "first_name": "Ursule"}),
    )
    .await;
    let candidate = &found["candidates"][0];
    assert_eq!(candidate["handle"], ursule.as_str());
    assert_eq!(candidate["alternate_names"], json!(["Vernay"]));
    assert_eq!(candidate["score"], 40 + 30 - 2);
    assert_eq!(
        reasons(candidate),
        [
            "matched on the alternate name Vernay",
            "same surname",
            "same first name"
        ]
    );

    // Another first name under that married name is a different person, and is not listed.
    let found = find(
        &harness,
        json!({"surname": "Vernay", "first_name": "Agathe"}),
    )
    .await;
    assert_eq!(found["candidates"], json!([]));
    assert_eq!(found["same_surname_other_first_name"], 1);
}

#[tokio::test]
async fn nothing_is_written() {
    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let pierre = seed.person("Pierre", "Lambertin", MALE, Some(on(3, 5, 1851)));
    let marie = seed.person("Marie", "Kessler", FEMALE, None);
    seed.family(Some(&pierre), Some(&marie), &[]);
    seed.post(&fixture).await;
    let harness = connect(&fixture).await;
    let snapshot = || async {
        let people = harness.call(
            "list_objects",
            json!({"object_type": "person", "strip": false}),
        );
        let families = harness.call(
            "list_objects",
            json!({"object_type": "family", "strip": false}),
        );
        (expect_ok(people.await), expect_ok(families.await))
    };

    let before = snapshot().await;
    find(
        &harness,
        json!({"surname": "Lambertain", "first_name": "Pierre", "spouse": "Marie Kessler"}),
    )
    .await;
    find(
        &harness,
        json!({"mode": "couple", "father": pierre, "mother": marie}),
    )
    .await;
    assert_eq!(snapshot().await, before);
}

/// A relative that is neither a known person nor a name can only be told once the tree has
/// been read (the other argument checks need no server: see `mcp_server_tests.rs`).
#[tokio::test]
async fn a_relative_that_is_no_person_and_no_name_is_refused() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let error = expect_error_text(
        harness
            .call(
                "find_duplicates",
                json!({"surname": "Kessler", "father": " - "}),
            )
            .await,
    );
    assert!(
        error.contains("`father`: \"-\" is neither a person of the tree"),
        "got: {error}"
    );
}

/// The measurement asked for with the tool: a tree of 5,000 people, built with
/// `POST /api/objects/` (250 objects a request), then three calls in each mode. Building the
/// tree takes minutes, so this is not part of the normal suite:
///
///     cargo test --test duplicates_tests five_thousand -- --ignored --nocapture
#[tokio::test]
#[ignore = "builds a 5,000-person tree; run by hand to measure"]
async fn five_thousand_people_are_compared_in_a_few_requests() {
    const PEOPLE: usize = 5000;
    const STARTS: [&str; 20] = [
        "Bar", "Cal", "Dor", "Fen", "Gar", "Hal", "Jor", "Kes", "Lam", "Mar", "Nor", "Pel", "Quin",
        "Ros", "Sal", "Tis", "Vau", "Wal", "Xan", "Zel",
    ];
    const ENDS: [&str; 15] = [
        "bertin", "val", "sandol", "brel", "zola", "pera", "nois", "court", "mont", "vier", "tane",
        "lier", "dier", "rand", "sler",
    ];
    const MEN: [&str; 10] = [
        "Jean", "Pierre", "Louis", "Paul", "Joseph", "Henri", "Marc", "Luc", "Yves", "Guy",
    ];
    const WOMEN: [&str; 10] = [
        "Marie", "Anne", "Rose", "Jeanne", "Louise", "Claire", "Lucie", "Alice", "Julie", "Irma",
    ];

    let fixture = TestFixture::new().await;
    let mut seed = Seed::default();
    let mut men = Vec::new();
    let mut women = Vec::new();
    for i in 0..PEOPLE {
        let surname = format!("{}{}", STARTS[i * 7 % 20], ENDS[i * 11 % 15]);
        let year = 1700 + (i * 37 % 200) as i32;
        // Four in five have a birth: a full date, a year, or an estimate.
        let birth = match i % 5 {
            0 => None,
            1 | 2 => Some(on(1 + (i % 28) as i32, 1 + (i % 12) as i32, year)),
            3 => Some(on(0, 0, year)),
            _ => Some(estimated(year)),
        };
        if i % 2 == 0 {
            let first_name = format!("{} {}", MEN[i * 3 % 10], MEN[i * 7 % 10]);
            men.push(seed.person(&first_name, &surname, MALE, birth));
        } else {
            women.push(seed.person(WOMEN[i * 3 % 10], &surname, FEMALE, birth));
        }
    }
    // 1,500 couples, each with one child taken from the people who are in no couple.
    for i in 0..1500 {
        let child = if i % 2 == 0 {
            &men[1500 + i / 2]
        } else {
            &women[1500 + i / 2]
        };
        seed.family(Some(&men[i]), Some(&women[i]), &[child]);
    }
    // The duplicates to find: a man under two spellings, and his marriage entered twice.
    let joseph = seed.person("Joseph", "Lambertain", MALE, Some(estimated(1849)));
    let wife = seed.person("Anna", "Quessler", FEMALE, None);
    let family = seed.family(Some(&joseph), Some(&wife), &[]);
    let joseph_again = seed.person("Jean Joseph", "Lambertin", MALE, Some(on(3, 5, 1851)));
    let wife_again = seed.person("Anna", "Kessler", FEMALE, None);
    let family_again = seed.family(Some(&joseph_again), Some(&wife_again), &[]);

    let objects = seed.objects.len();
    let requests = objects.div_ceil(Seed::OBJECTS_PER_REQUEST);
    let start = std::time::Instant::now();
    seed.post(&fixture).await;
    println!(
        "built {objects} objects in {requests} requests: {:.1?}",
        start.elapsed()
    );

    let harness = connect(&fixture).await;
    for round in 1..=3 {
        let start = std::time::Instant::now();
        let found = find(
            &harness,
            json!({
                "surname": "Lambertin",
                "first_name": "Jean Joseph",
                "gender": 1,
                "birth": "1851-05-03",
                "spouse": "Anna Kessler",
            }),
        )
        .await;
        let candidate = start.elapsed();
        assert_eq!(found["people_compared"], PEOPLE + 4);
        let handles: Vec<&str> = found["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["handle"].as_str())
            .collect();
        assert_eq!(
            handles[..2],
            [joseph_again.as_str(), joseph.as_str()],
            "got: {found}"
        );

        let start = std::time::Instant::now();
        let found = find(
            &harness,
            json!({"mode": "couple", "father": "Joseph Lambertin", "mother": "Anna Kessler"}),
        )
        .await;
        let couple = start.elapsed();
        let handles: Vec<&str> = found["families"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["handle"].as_str())
            .collect();
        assert_eq!(
            handles,
            [family_again.as_str(), family.as_str()],
            "got: {found}"
        );
        println!("round {round}: candidate {candidate:.1?}, couple {couple:.1?}");
    }
}
