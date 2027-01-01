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

//! Gramps Web's own genealogical checks (`POST /api/trees/-/verify`: impossible ages,
//! marriage before birth, ...). They judge the data, not its structure, so they are an
//! option next to the integrity checks and never replace them.
//!
//! Without a task queue the server answers 201 with the results; with one it answers 202
//! with a task, which is polled for a bounded time. Whatever goes wrong here becomes a
//! status in the report: it must not cost the caller the structural findings.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::Value;

use super::{checks::ObjectRef, fetch::excerpt};
use crate::client::{Error, GrampsClient, Result};

/// How long, and how often, a queued verification is waited for.
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    pub interval: Duration,
    pub max: Duration,
}

impl Default for Wait {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(2),
            max: Duration::from_secs(30),
        }
    }
}

/// How a verification ended, as far as this call could see.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done(Vec<Value>),
    /// Still queued or running when the wait ran out.
    Running(String),
    Failed(String),
    Skipped(String),
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct VerifyFinding {
    pub severity: String,
    pub message: String,
    /// The person or family, as Gramps Web names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<i64>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// "done", "running", "failed" or "skipped".
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<usize>,
    /// Findings `handles` or `changed_since` left out: the tree has them, outside the scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_scope: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<VerifyFinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Starts a verification of the whole tree and waits for it within `wait`.
pub async fn run(client: &GrampsClient, wait: Wait, requests: &mut usize) -> Outcome {
    *requests += 1;
    let started = client
        .post::<_, Value>("/api/trees/-/verify", &serde_json::json!({}))
        .await;
    match classify_start(started) {
        Start::Results(items) => Outcome::Done(items),
        Start::Task(id) => poll(client, id, wait, requests).await,
        Start::Failed(why) => Outcome::Failed(why),
        Start::Skipped(why) => Outcome::Skipped(why),
    }
}

/// Picks up a verification an earlier call left running.
pub async fn resume(
    client: &GrampsClient,
    task_id: &str,
    wait: Wait,
    requests: &mut usize,
) -> Outcome {
    poll(client, task_id.to_string(), wait, requests).await
}

async fn poll(client: &GrampsClient, id: String, wait: Wait, requests: &mut usize) -> Outcome {
    let path = format!("/api/tasks/{}", urlencoding::encode(&id));
    let deadline = Instant::now() + wait.max;
    loop {
        *requests += 1;
        match classify_task(client.get::<Value>(&path).await) {
            Task::Done(items) => return Outcome::Done(items),
            Task::Failed(why) => return Outcome::Failed(why),
            Task::Pending => {}
        }
        if Instant::now() + wait.interval > deadline {
            return Outcome::Running(id);
        }
        tokio::time::sleep(wait.interval).await;
    }
}

#[derive(Debug, PartialEq)]
enum Start {
    Results(Vec<Value>),
    Task(String),
    Failed(String),
    Skipped(String),
}

fn classify_start(answer: Result<Value>) -> Start {
    match answer {
        Ok(Value::Array(items)) => Start::Results(items),
        Ok(body) => match body["task"]["id"].as_str() {
            Some(id) => Start::Task(id.to_string()),
            None => Start::Failed(format!(
                "POST /api/trees/-/verify answered neither results nor a task: {}",
                excerpt(&body.to_string())
            )),
        },
        Err(
            Error::NotFound(_)
            | Error::Api {
                status: 405 | 501, ..
            },
        ) => {
            Start::Skipped("not supported by this server: no POST /api/trees/-/verify".to_string())
        }
        Err(Error::Api { status: 403, .. }) => Start::Skipped(
            "this account may not run it: Gramps Web asks for the permission to view private \
             records"
                .to_string(),
        ),
        Err(Error::Api { status, body }) if status >= 500 => Start::Failed(format!(
            "Gramps Web answered {status}: {}. Its verification can fail on a tree with \
             broken references: fix the structural findings, then try again.",
            excerpt(&body)
        )),
        Err(e) => Start::Failed(e.to_string()),
    }
}

#[derive(Debug, PartialEq)]
enum Task {
    Done(Vec<Value>),
    Pending,
    Failed(String),
}

fn classify_task(answer: Result<Value>) -> Task {
    let body = match answer {
        Ok(body) => body,
        Err(e) => return Task::Failed(format!("reading the task failed: {e}")),
    };
    match body["state"].as_str().unwrap_or_default() {
        "SUCCESS" => match &body["result_object"] {
            Value::Array(items) => Task::Done(items.clone()),
            // Older servers only give the result as a JSON string.
            _ => match body["result"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Vec<Value>>(text).ok())
            {
                Some(items) => Task::Done(items),
                None => Task::Failed("the task succeeded without a readable result".to_string()),
            },
        },
        state @ ("FAILURE" | "REVOKED") => Task::Failed(format!(
            "the verification task ended in {state}: {}",
            excerpt(body["info"].as_str().unwrap_or_default())
        )),
        _ => Task::Pending,
    }
}

fn finding(item: &Value) -> VerifyFinding {
    let text = |key: &str| item[key].as_str().filter(|s| !s.is_empty());
    VerifyFinding {
        severity: text("severity").unwrap_or("warning").to_string(),
        message: text("message").unwrap_or_default().to_string(),
        name: text("name").map(str::to_string),
        object: text("object_handle").map(|handle| ObjectRef {
            kind: match text("object_type") {
                Some("Family") => "family",
                _ => "person",
            },
            handle: handle.to_string(),
            gramps_id: text("object_id").map(str::to_string),
        }),
        rule_id: item["rule_id"].as_i64(),
    }
}

/// Turns an outcome into its report: results restricted to `in_scope` (the endpoint
/// itself always covers the whole tree), errors first, at most `limit` of them.
pub fn report(outcome: Outcome, in_scope: Option<&HashSet<&str>>, limit: usize) -> VerifyReport {
    match outcome {
        Outcome::Done(items) => {
            let mut findings: Vec<VerifyFinding> = items
                .iter()
                .map(finding)
                .filter(|f| match (in_scope, &f.object) {
                    (Some(in_scope), Some(object)) => in_scope.contains(object.handle.as_str()),
                    (Some(_), None) => false,
                    (None, _) => true,
                })
                .collect();
            let outside = items.len() - findings.len();
            findings.sort_by_key(|f| f.severity != "error");
            let total = findings.len();
            findings.truncate(limit);
            VerifyReport {
                status: "done",
                total: Some(total),
                returned: Some(findings.len()),
                outside_scope: (outside > 0).then_some(outside),
                note: (findings.len() < total)
                    .then(|| format!("`limit` ({limit}) cut the verify findings.")),
                findings,
                ..VerifyReport::default()
            }
        }
        Outcome::Running(task_id) => VerifyReport {
            status: "running",
            note: Some(
                "The verification is still running on the server. Call check_integrity again \
                 later with `verify_task_id` set to this task_id to get its result."
                    .to_string(),
            ),
            task_id: Some(task_id),
            ..VerifyReport::default()
        },
        Outcome::Failed(why) => VerifyReport {
            status: "failed",
            note: Some(why),
            ..VerifyReport::default()
        },
        Outcome::Skipped(why) => VerifyReport {
            status: "skipped",
            note: Some(why),
            ..VerifyReport::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(severity: &str, handle: &str) -> Value {
        json!({
            "message": "Unknown gender", "name": "Quillfeather, Anselm",
            "object_handle": handle, "object_id": "I0001", "object_type": "Person",
            "rule_id": 8, "rule_params": [], "severity": severity,
        })
    }

    #[test]
    fn start_tells_results_from_a_task() {
        assert_eq!(
            classify_start(Ok(json!([item("warning", "p1")]))),
            Start::Results(vec![item("warning", "p1")])
        );
        assert_eq!(
            classify_start(Ok(json!({"task": {"href": "/api/tasks/abc", "id": "abc"}}))),
            Start::Task("abc".to_string())
        );
        assert!(matches!(
            classify_start(Ok(json!({"unexpected": true}))),
            Start::Failed(_)
        ));
    }

    #[test]
    fn start_degrades_on_servers_that_cannot_verify() {
        let Start::Skipped(why) = classify_start(Err(Error::NotFound("/x".into()))) else {
            panic!("a missing endpoint should be skipped");
        };
        assert!(why.contains("not supported by this server"), "{why}");

        let forbidden = Error::Api {
            status: 403,
            body: String::new(),
        };
        assert!(matches!(classify_start(Err(forbidden)), Start::Skipped(_)));

        let crashed = Error::Api {
            status: 500,
            body: "Handle abc not found".into(),
        };
        let Start::Failed(why) = classify_start(Err(crashed)) else {
            panic!("a server error should be reported as failed");
        };
        assert!(why.contains("Handle abc not found"), "{why}");
        assert!(why.contains("broken references"), "{why}");
    }

    #[test]
    fn task_states_are_read() {
        assert_eq!(
            classify_task(Ok(json!({"state": "PENDING"}))),
            Task::Pending
        );
        assert_eq!(
            classify_task(Ok(json!({"state": "STARTED"}))),
            Task::Pending
        );
        assert_eq!(
            classify_task(Ok(
                json!({"state": "SUCCESS", "result_object": [item("error", "p1")]})
            )),
            Task::Done(vec![item("error", "p1")])
        );
        assert_eq!(
            classify_task(Ok(json!({"state": "SUCCESS", "result": "[]"}))),
            Task::Done(vec![])
        );
        let Task::Failed(why) = classify_task(Ok(
            json!({"state": "FAILURE", "info": "Handle abc not found"}),
        )) else {
            panic!("FAILURE should be reported as failed");
        };
        assert!(why.contains("Handle abc not found"), "{why}");
        assert!(matches!(
            classify_task(Err(Error::Parse("x".into()))),
            Task::Failed(_)
        ));
    }

    #[test]
    fn report_puts_errors_first_and_applies_scope_and_limit() {
        let items = vec![
            item("warning", "p1"),
            item("error", "p2"),
            item("warning", "p3"),
        ];
        let all = report(Outcome::Done(items.clone()), None, 50);
        assert_eq!(
            (all.status, all.total, all.returned),
            ("done", Some(3), Some(3))
        );
        assert_eq!(all.findings[0].severity, "error");
        assert_eq!(
            all.findings[0].object,
            Some(ObjectRef {
                kind: "person",
                handle: "p2".to_string(),
                gramps_id: Some("I0001".to_string()),
            })
        );
        assert_eq!(all.findings[0].rule_id, Some(8));

        let cut = report(Outcome::Done(items.clone()), None, 1);
        assert_eq!((cut.total, cut.returned), (Some(3), Some(1)));
        assert!(cut.note.is_some());

        let scope = HashSet::from(["p3"]);
        let scoped = report(Outcome::Done(items), Some(&scope), 50);
        assert_eq!(scoped.total, Some(1));
        assert_eq!(scoped.findings[0].object.as_ref().unwrap().handle, "p3");
        // What the scope left out is counted, so an empty answer is not read as "sound".
        assert_eq!(scoped.outside_scope, Some(2));
        assert_eq!(all.outside_scope, None);
    }

    #[test]
    fn report_gives_the_task_id_of_a_running_verification() {
        let running = report(Outcome::Running("abc".into()), None, 50);
        assert_eq!(running.status, "running");
        assert_eq!(running.task_id.as_deref(), Some("abc"));
        assert!(running.note.unwrap().contains("verify_task_id"));

        let skipped = report(
            Outcome::Skipped("not supported by this server".into()),
            None,
            50,
        );
        assert_eq!(skipped.status, "skipped");
        let text = serde_json::to_string(&skipped).unwrap();
        assert_eq!(
            text,
            r#"{"status":"skipped","note":"not supported by this server"}"#
        );
    }
}
