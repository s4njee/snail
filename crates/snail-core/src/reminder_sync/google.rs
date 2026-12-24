//! Google Tasks v1. Due dates are civil dates even though the wire type is RFC 3339.

use std::{collections::HashSet, io::Read, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{DateTime, NaiveDate};
use reqwest::{Method, StatusCode, Url, blocking::Client};
use serde_json::{Value, json};

use super::*;
use crate::providers::gmail::TokenSource;

/// Google denied a precondition. The sync plan must be rebuilt against server state.
#[derive(Debug)]
pub struct StaleGoogleTask;
impl std::fmt::Display for StaleGoogleTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The task changed on Google while Snail was syncing.")
    }
}
impl std::error::Error for StaleGoogleTask {}

pub struct GoogleTasks {
    client: Client,
    endpoint: Url,
    token: Arc<dyn TokenSource>,
}

impl GoogleTasks {
    pub fn new(token: Arc<dyn TokenSource>) -> Result<Self> {
        Ok(Self {
            client: crate::proxy::http()
                .timeout(Duration::from_secs(35))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            endpoint: Url::parse("https://tasks.googleapis.com/tasks/v1/")?,
            token,
        })
    }

    fn url(&self, path: &[&str]) -> Url {
        let mut url = self.endpoint.clone();
        url.path_segments_mut()
            .unwrap()
            .pop_if_empty()
            .extend(path.iter());
        url
    }

    fn send(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<Value> {
        let token = self.token.access_token()?;
        let mut request = self.client.request(method, url).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(etag) = etag {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        let response = request.send()?;
        match response.status() {
            StatusCode::PRECONDITION_FAILED => return Err(StaleGoogleTask.into()),
            StatusCode::FORBIDDEN => {
                return Err(anyhow!(
                    "Google Tasks access was denied. Reconnect Google with Tasks permission, and make sure the Google Tasks API is enabled for the OAuth client."
                ));
            }
            StatusCode::NO_CONTENT => return Ok(Value::Null),
            _ => {}
        }
        let response = response.error_for_status()?;
        let mut bytes = Vec::new();
        response
            .take((MAX_IMPORT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_IMPORT_BYTES,
            "Google Tasks returned an oversized page."
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn pages(&self, path: &[&str], params: &[(&str, &str)]) -> Result<Vec<Value>> {
        let base = self.url(path);
        let mut cursor = None;
        let mut seen = HashSet::new();
        let mut values = Vec::new();
        loop {
            let mut page = base.clone();
            page.query_pairs_mut().extend_pairs(params);
            if let Some(token) = cursor.as_deref() {
                page.query_pairs_mut().append_pair("pageToken", token);
            }
            let result = self.send(Method::GET, page, None, None)?;
            ensure!(result.is_object(), "Google Tasks returned an invalid list.");
            if let Some(items) = result.get("items") {
                values.extend(
                    items
                        .as_array()
                        .context("Google Tasks returned an invalid list of items.")?
                        .iter()
                        .cloned(),
                );
            }
            cursor = result["nextPageToken"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let Some(current) = cursor.clone() else {
                break;
            };
            ensure!(
                seen.insert(current),
                "Google Tasks repeated its page token."
            );
            ensure!(seen.len() <= 2000, "Google Tasks returned too many pages.");
        }
        Ok(values)
    }
}

impl TaskProvider for GoogleTasks {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Google
    }
    fn lists(&self) -> Result<Vec<TaskList>> {
        self.pages(&["users", "@me", "lists"], &[("maxResults", "100")])?
            .into_iter()
            .map(|item| {
                Ok(TaskList {
                    id: required(&item, "id")?,
                    name: required(&item, "title")?,
                })
            })
            .collect()
    }

    fn tasks(&self, list: &str) -> Result<Vec<RemoteTask>> {
        self.pages(
            &["lists", list, "tasks"],
            &[
                ("maxResults", "100"),
                ("showCompleted", "true"),
                ("showHidden", "true"),
                ("showDeleted", "true"),
                ("showAssigned", "true"),
            ],
        )?
        .iter()
        .filter(|value| value["deleted"].as_bool() != Some(true))
        .map(decode)
        .collect()
    }

    fn save(
        &self,
        list: &str,
        _uid: &str,
        fields: &TaskFields,
        current: Option<&RemoteTask>,
    ) -> Result<RemoteTask> {
        let mut url = if let Some(current) = current {
            self.url(&["lists", list, "tasks", &current.id])
        } else {
            self.url(&["lists", list, "tasks"])
        };
        if current.is_none()
            && let Some(parent) = fields.parent.as_deref()
        {
            url.query_pairs_mut().append_pair("parent", parent);
        }
        let body = encode(fields)?;
        let etag = current.and_then(|task| task.etag.as_deref());
        if let Some(current) = current {
            ensure!(
                etag.is_some(),
                "Google did not supply an ETag for this task."
            );
            if fields.parent != current.fields.parent {
                // tasks.move is the only API operation that changes parent. Send it before
                // patching fields, so the PATCH can use the ETag returned by the move.
                let mut relocation = self.url(&["lists", list, "tasks", &current.id, "move"]);
                if let Some(parent) = fields.parent.as_deref() {
                    relocation.query_pairs_mut().append_pair("parent", parent);
                }
                let moved = decode(&self.send(Method::POST, relocation, None, etag)?)?;
                ensure!(
                    moved.etag.is_some(),
                    "Google did not supply an ETag after the move."
                );
                return decode(&self.send(
                    Method::PATCH,
                    url,
                    Some(&body),
                    moved.etag.as_deref(),
                )?);
            }
        }
        decode(&self.send(
            if current.is_some() {
                Method::PATCH
            } else {
                Method::POST
            },
            url,
            Some(&body),
            etag,
        )?)
    }

    fn delete(&self, list: &str, current: &RemoteTask) -> Result<()> {
        let etag = current
            .etag
            .as_deref()
            .context("Google did not supply an ETag for this task.")?;
        self.send(
            Method::DELETE,
            self.url(&["lists", list, "tasks", &current.id]),
            None,
            Some(etag),
        )?;
        Ok(())
    }
}

fn required(value: &Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .with_context(|| format!("Google Tasks did not return {key}."))
        .map(str::to_string)
}

fn decode(value: &Value) -> Result<RemoteTask> {
    let id = required(value, "id")?;
    let due = value["due"]
        .as_str()
        .map(|value| {
            let date = value
                .get(..10)
                .context("Google returned an invalid due date.")?;
            Ok::<_, anyhow::Error>(Due::on(NaiveDate::parse_from_str(date, "%Y-%m-%d")?))
        })
        .transpose()?;
    let completed_at = if value["status"].as_str() == Some("completed") {
        Some(
            value["completed"]
                .as_str()
                .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
                .map_or(0, |at| at.timestamp()),
        )
    } else {
        None
    };
    Ok(RemoteTask {
        id: id.clone(),
        uid: id,
        etag: value["etag"].as_str().map(str::to_string),
        raw: None,
        read_only: value.get("assignmentInfo").is_some_and(Value::is_object),
        fields: TaskFields {
            title: value["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Untitled reminder")
                .into(),
            notes: value["notes"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            due,
            completed_at,
            parent: value["parent"].as_str().map(str::to_string),
            ..Default::default()
        },
    })
}

fn encode(fields: &TaskFields) -> Result<Value> {
    ensure!(
        fields.title.chars().count() <= 1024,
        "Google Tasks can hold up to 1024 characters in a title."
    );
    ensure!(
        fields
            .notes
            .as_ref()
            .is_none_or(|note| note.chars().count() <= 8192),
        "Google Tasks can hold up to 8192 characters of notes."
    );
    let due = fields
        .due
        .as_ref()
        .map(|due| format!("{}T00:00:00.000Z", due.date));
    let status = if fields.completed_at.is_some() {
        "completed"
    } else {
        "needsAction"
    };
    let completed = fields
        .completed_at
        .map(|ts| {
            DateTime::from_timestamp(ts, 0)
                .context("The completion timestamp is out of range.")
                .map(|stamp| stamp.to_rfc3339())
        })
        .transpose()?;
    Ok(
        json!({"title":fields.title,"notes":fields.notes,"due":due,"status":status,"completed":completed}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn task_pages_and_conditional_writes_keep_google_specific_wire_rules() {
        use crate::reminder_sync::wire::{Request, bind};
        let (listener, base) = bind();
        let mut provider = GoogleTasks::new(Arc::new(crate::providers::gmail::FixedToken(
            "fixture".into(),
        )))
        .unwrap();
        provider.endpoint = Url::parse(&format!("{base}/tasks/v1/")).unwrap();
        let server = std::thread::spawn(move || {
            let req = Request::next(&listener);
            assert!(
                req.first
                    .starts_with("GET /tasks/v1/lists/list%2Ffixture/tasks?")
            );
            for option in [
                "showCompleted=true",
                "showDeleted=true",
                "showHidden=true",
                "showAssigned=true",
            ] {
                assert!(req.first.contains(option));
            }
            req.respond("200 OK","Content-Type: application/json\r\n",r#"{"items":[{"id":"one","title":"V1","etag":"\"original\"","due":"2026-12-04T00:00:00Z"}],"nextPageToken":"page 2"}"#);
            let req = Request::next(&listener);
            assert!(req.first.contains("pageToken=page+2"));
            req.respond(
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"items":[{"id":"gone","deleted":true}]}"#,
            );
            let req = Request::next(&listener);
            assert_eq!(
                req.first,
                "PATCH /tasks/v1/lists/list%2Ffixture/tasks/one HTTP/1.1"
            );
            assert!(req.headers.iter().any(|h| h == "if-match: \"original\""));
            let body: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(body["title"], "V2");
            assert_eq!(body["due"], "2026-12-04T00:00:00.000Z");
            assert!(body.get("priority").is_none());
            req.respond("412 Precondition Failed", "", "");
        });
        let tasks = provider.tasks("list/fixture").unwrap();
        assert_eq!(tasks.len(), 1);
        let edited = TaskFields {
            title: "V2".into(),
            ..tasks[0].fields.clone()
        };
        let err = provider
            .save("list/fixture", "one", &edited, Some(&tasks[0]))
            .unwrap_err();
        assert!(err.downcast_ref::<StaleGoogleTask>().is_some());
        server.join().unwrap();
    }

    #[test]
    fn midnight_is_a_civil_date_and_private_fields_do_not_leave_snail() {
        let remote = decode(
            &json!({"id":"task","title":"Note","due":"2026-12-04T00:00:00.000Z","parent":"parent"}),
        )
        .unwrap();
        let mut task = remote.fields;
        task.due.as_mut().unwrap().minute = Some(1200);
        task.labels.push("private".into());
        task.priority = Some(1);
        let wire = encode(&task).unwrap();
        assert_eq!(wire["due"], "2026-12-04T00:00:00.000Z");
        assert!(wire.get("labels").is_none());
        assert!(wire.get("priority").is_none());
        assert!(wire.get("parent").is_none());
    }
}
