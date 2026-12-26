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

//! What `check_integrity` answers: counts per check first, findings after, and a plain
//! statement of anything that was cut or not run. Pure, like the checks.

use std::collections::HashSet;

use serde::{Serialize, Serializer};

use super::{
    checks::{Check, Finding},
    model::{Kind, Tree},
    verify::VerifyReport,
};

/// A JSON object whose keys keep the order they were pushed in (serde_json sorts the keys
/// of a `Value`; a report reads better in the order of the checks).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ordered<V>(pub Vec<(&'static str, V)>);

impl<V> Ordered<V> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

impl<V: Serialize> Serialize for Ordered<V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(k, v)| (k, v)))
    }
}

/// What the caller asked to restrict the report to.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scope<'a> {
    pub handles: Option<&'a [String]>,
    pub changed_since: Option<i64>,
}

#[derive(Debug, Default, Serialize)]
pub struct ScopeReport {
    pub whole_tree: bool,
    /// Handles given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handles: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_since: Option<i64>,
    /// Objects the scope selects among those read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objects: Option<usize>,
    /// Handles given that match no object of the types this run read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub handles_not_read: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub scope: ScopeReport,
    /// Objects read, per type.
    pub scanned: Ordered<usize>,
    /// HTTP requests this call made to Gramps Web.
    pub requests: usize,
    /// Findings per check, within the scope. Complete whatever `limit` is.
    pub counts: Ordered<usize>,
    /// Findings per check that `handles` or `changed_since` left out of this report: the
    /// tree has them, on objects outside the scope. Only the checks that have some.
    #[serde(skip_serializing_if = "Ordered::is_empty")]
    pub outside_scope: Ordered<usize>,
    /// Checks that did not run, and why.
    #[serde(skip_serializing_if = "Ordered::is_empty")]
    pub skipped: Ordered<String>,
    /// Checks with more findings than `findings` shows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<&'static str>,
    pub total: usize,
    pub returned: usize,
    pub findings: Vec<Finding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyReport>,
}

/// How one check ended.
#[derive(Debug)]
pub enum Outcome {
    Ran(Vec<Finding>),
    Skipped(String),
}

/// The handles a scope selects among the objects read; `None` for the whole tree.
pub fn objects_in_scope<'a>(tree: &'a Tree, scope: &Scope) -> Option<HashSet<&'a str>> {
    if scope.handles.is_none() && scope.changed_since.is_none() {
        return None;
    }
    let wanted: Option<HashSet<&str>> = scope
        .handles
        .map(|handles| handles.iter().map(String::as_str).collect());
    Some(
        tree.all()
            .filter(|(_, base)| scope.changed_since.is_none_or(|since| base.change >= since))
            .map(|(_, base)| base.handle.as_str())
            .filter(|handle| wanted.as_ref().is_none_or(|w| w.contains(handle)))
            .collect(),
    )
}

/// How many findings each check gets when there are more than `limit`: an equal share,
/// what one check does not use going to the others, the most severe served first. Every
/// kind of problem stays visible, instead of the first check taking all the room.
fn shares(available: &[usize], limit: usize) -> Vec<usize> {
    let mut given = vec![0; available.len()];
    let mut left = limit;
    loop {
        let open: Vec<usize> = (0..available.len())
            .filter(|&i| given[i] < available[i])
            .collect();
        if open.is_empty() || left == 0 {
            return given;
        }
        let share = (left / open.len()).max(1);
        for i in open {
            let take = share.min(available[i] - given[i]).min(left);
            given[i] += take;
            left -= take;
        }
    }
}

/// Assembles the report: applies the scope, counts, then keeps at most `limit` findings.
/// `outcomes` is expected in report order ([`Check::ALL`]).
pub fn build(
    tree: &Tree,
    kinds_read: &[Kind],
    outcomes: Vec<(Check, Outcome)>,
    scope: &Scope,
    limit: usize,
) -> Report {
    let in_scope = objects_in_scope(tree, scope);
    let mut report = Report {
        scope: ScopeReport {
            whole_tree: in_scope.is_none(),
            handles: scope.handles.map(<[String]>::len),
            changed_since: scope.changed_since,
            objects: in_scope.as_ref().map(HashSet::len),
            handles_not_read: match (&in_scope, scope.handles, scope.changed_since) {
                // With `changed_since` too, a handle may simply be older: not a miss.
                (Some(found), Some(handles), None) => handles
                    .iter()
                    .filter(|h| !found.contains(h.as_str()))
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            },
        },
        scanned: Ordered(
            kinds_read
                .iter()
                .map(|&kind| (kind.endpoint(), tree.count(kind)))
                .collect(),
        ),
        ..Report::default()
    };

    let mut ran: Vec<(Check, Vec<Finding>)> = Vec::new();
    for (check, outcome) in outcomes {
        match outcome {
            Outcome::Skipped(reason) => report.skipped.0.push((check.name(), reason)),
            Outcome::Ran(mut findings) => {
                if let Some(in_scope) = &in_scope {
                    let all = findings.len();
                    findings.retain(|f| {
                        f.objects
                            .iter()
                            .any(|o| in_scope.contains(o.handle.as_str()))
                    });
                    if findings.len() < all {
                        report
                            .outside_scope
                            .0
                            .push((check.name(), all - findings.len()));
                    }
                }
                report.counts.0.push((check.name(), findings.len()));
                ran.push((check, findings));
            }
        }
    }

    let available: Vec<usize> = ran.iter().map(|(_, findings)| findings.len()).collect();
    let given = shares(&available, limit);
    report.total = available.iter().sum();
    for ((check, mut findings), keep) in ran.into_iter().zip(given) {
        if keep < findings.len() {
            report.truncated.push(check.name());
            findings.truncate(keep);
        }
        report.findings.append(&mut findings);
    }
    report.returned = report.findings.len();
    let outside: usize = report.outside_scope.0.iter().map(|(_, n)| n).sum();
    if outside > 0 {
        report.notes.push(format!(
            "{outside} more finding(s) are on objects outside the scope (`outside_scope`): \
             the zero counts here do not mean the tree is sound. An edit can break an \
             object it did not touch. Call again without `handles` and `changed_since` to \
             see them."
        ));
    }
    if !report.truncated.is_empty() {
        report.notes.push(format!(
            "`limit` ({limit}) cut the findings of the checks in `truncated`; `counts` is \
             complete. To see the rest of one, call again with `checks` set to it and a \
             higher `limit`."
        ));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::super::checks::Severity;
    use super::super::model::Index;
    use super::*;
    use serde_json::json;

    #[test]
    fn shares_split_the_limit_and_pass_on_what_is_not_used() {
        assert_eq!(shares(&[3, 0, 2], 10), vec![3, 0, 2]);
        assert_eq!(shares(&[100, 2, 100], 10), vec![4, 2, 4]);
        assert_eq!(shares(&[100, 100, 100], 10), vec![4, 3, 3]);
        // Fewer slots than checks: the first (most severe) are served.
        assert_eq!(shares(&[5, 5, 5], 2), vec![1, 1, 0]);
        assert_eq!(shares(&[5, 5], 0), vec![0, 0]);
        assert_eq!(shares(&[], 5), Vec::<usize>::new());
    }

    fn broken_tree() -> Tree {
        let mut tree = Tree::default();
        tree.add_rows(
            Kind::Person,
            &[
                json!({"handle": "p1", "gramps_id": "I0001", "change": 100, "family_list": ["gone1"]}),
                json!({"handle": "p2", "gramps_id": "I0002", "change": 200, "family_list": ["gone2"]}),
                json!({"handle": "p3", "gramps_id": "I0003", "change": 300, "family_list": ["gone3", "f1"]}),
            ],
        );
        tree.add_rows(
            Kind::Family,
            &[json!({"handle": "f1", "gramps_id": "F0001", "change": 50})],
        );
        tree.mark_loaded(Kind::Person);
        tree.mark_loaded(Kind::Family);
        tree
    }

    fn outcomes(tree: &Tree) -> Vec<(Check, Outcome)> {
        let index = Index::new(tree);
        vec![
            (
                Check::FamilyBacklinks,
                Outcome::Ran(Check::FamilyBacklinks.run(&index)),
            ),
            (
                Check::NotAFamily,
                Outcome::Ran(Check::NotAFamily.run(&index)),
            ),
            (
                Check::MissingReference,
                Outcome::Skipped("not supported by this server: no notes".into()),
            ),
        ]
    }

    const READ: [Kind; 2] = [Kind::Person, Kind::Family];

    #[test]
    fn whole_tree_report_counts_every_check_and_says_what_was_skipped() {
        let tree = broken_tree();
        let report = build(&tree, &READ, outcomes(&tree), &Scope::default(), 50);
        assert!(report.scope.whole_tree);
        assert_eq!(
            report.scanned,
            Ordered(vec![("people", 3), ("families", 1)])
        );
        assert_eq!(
            report.counts,
            Ordered(vec![("family_backlinks", 1), ("not_a_family", 3)])
        );
        assert_eq!(
            report.skipped.get("missing_reference").map(String::as_str),
            Some("not supported by this server: no notes")
        );
        assert_eq!((report.total, report.returned), (4, 4));
        assert!(report.truncated.is_empty());
        assert!(report.notes.is_empty());
        assert_eq!(report.findings[0].severity, Severity::Error);
    }

    #[test]
    fn limit_cuts_findings_but_not_counts() {
        let tree = broken_tree();
        let report = build(&tree, &READ, outcomes(&tree), &Scope::default(), 2);
        assert_eq!(report.counts.get("not_a_family"), Some(&3));
        assert_eq!((report.total, report.returned), (4, 2));
        // One slot each: the back-link finding is complete, not_a_family is cut.
        assert_eq!(report.truncated, vec!["not_a_family"]);
        assert_eq!(report.findings.len(), 2);
        assert_eq!(report.findings[0].check, Check::FamilyBacklinks);
        assert_eq!(report.findings[1].check, Check::NotAFamily);
        assert_eq!(report.notes.len(), 1);

        let counts_only = build(&tree, &READ, outcomes(&tree), &Scope::default(), 0);
        assert_eq!((counts_only.total, counts_only.returned), (4, 0));
        assert_eq!(
            counts_only.truncated,
            vec!["family_backlinks", "not_a_family"]
        );
    }

    #[test]
    fn handles_scope_keeps_findings_that_involve_one_of_them() {
        let tree = broken_tree();
        let handles = vec!["f1".to_string(), "nope".to_string()];
        let scope = Scope {
            handles: Some(&handles),
            changed_since: None,
        };
        let report = build(&tree, &READ, outcomes(&tree), &scope, 50);
        assert!(!report.scope.whole_tree);
        assert_eq!(report.scope.handles, Some(2));
        assert_eq!(report.scope.objects, Some(1));
        assert_eq!(report.scope.handles_not_read, vec!["nope"]);
        // Only the back-link finding names family f1; the person is its other object.
        assert_eq!(
            report.counts,
            Ordered(vec![("family_backlinks", 1), ("not_a_family", 0)])
        );
        assert_eq!(report.findings.len(), 1);
        // The three findings the scope left out are counted, and the report says so.
        assert_eq!(report.outside_scope, Ordered(vec![("not_a_family", 3)]));
        assert_eq!(report.notes.len(), 1);
        assert!(report.notes[0].starts_with("3 more finding(s) are on objects outside the scope"));
    }

    #[test]
    fn a_scope_that_hides_every_finding_does_not_look_like_a_sound_tree() {
        let tree = broken_tree();
        let scope = Scope {
            handles: None,
            changed_since: Some(4_102_444_800),
        };
        let report = build(&tree, &READ, outcomes(&tree), &scope, 50);
        assert_eq!((report.total, report.returned), (0, 0));
        assert_eq!(
            report.outside_scope,
            Ordered(vec![("family_backlinks", 1), ("not_a_family", 3)])
        );
        assert!(report.notes[0].contains("do not mean the tree is sound"));
        let text = serde_json::to_string(&report).unwrap();
        assert!(text.contains(r#""outside_scope":{"family_backlinks":1,"not_a_family":3}"#));

        // Without a scope, or when the scope hides nothing, the field is absent.
        let whole = build(&tree, &READ, outcomes(&tree), &Scope::default(), 50);
        assert!(whole.outside_scope.is_empty());
        assert!(!serde_json::to_string(&whole)
            .unwrap()
            .contains("outside_scope"));
    }

    #[test]
    fn changed_since_scope_keeps_findings_on_recent_objects() {
        let tree = broken_tree();
        let scope = Scope {
            handles: None,
            changed_since: Some(200),
        };
        let report = build(&tree, &READ, outcomes(&tree), &scope, 50);
        assert_eq!(report.scope.objects, Some(2));
        // p2 and p3 changed at or after 200; p3 carries two of the findings.
        assert_eq!(
            report.counts,
            Ordered(vec![("family_backlinks", 1), ("not_a_family", 2)])
        );

        let handles = vec!["p1".to_string(), "p3".to_string()];
        let both = Scope {
            handles: Some(&handles),
            changed_since: Some(200),
        };
        let report = build(&tree, &READ, outcomes(&tree), &both, 50);
        assert_eq!(report.scope.objects, Some(1));
        assert!(report.scope.handles_not_read.is_empty());
        assert_eq!(report.counts.get("not_a_family"), Some(&1));
    }

    #[test]
    fn report_serializes_counts_before_findings() {
        let tree = broken_tree();
        let report = build(&tree, &READ, outcomes(&tree), &Scope::default(), 50);
        let text = serde_json::to_string(&report).unwrap();
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("no {needle} in {text}"))
        };
        assert!(at("\"counts\"") < at("\"skipped\""));
        assert!(at("\"skipped\"") < at("\"findings\""));
        assert!(at("\"family_backlinks\"") < at("\"not_a_family\""));
        assert!(!text.contains("\"verify\""));
        assert!(!text.contains("\"truncated\""));
        assert!(text.contains(r#"{"type":"person","handle":"p3","gramps_id":"I0003"}"#));
    }
}
