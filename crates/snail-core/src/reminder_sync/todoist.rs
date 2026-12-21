//! One-time Todoist import. The API request is a full read-only Sync snapshot with no commands.

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Timelike};
use reqwest::blocking::Client;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

use super::*;
use crate::quickadd::{Mode, parse};

pub fn fetch(token: &str, today: NaiveDate, zone: &str) -> Result<ImportPlan> {
    ensure!(!token.trim().is_empty(), "Paste a Todoist API token first.");
    let client = Client::builder()
        .timeout(Duration::from_secs(40))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut response = client
        .post("https://api.todoist.com/api/v1/sync")
        .bearer_auth(token.trim())
        .form(&[
            ("sync_token", "*"),
            ("resource_types", r#"["projects","sections","items"]"#),
        ])
        .send()
        .map_err(|err| anyhow!("Could not reach the Todoist API: {err}"))?
        .error_for_status()
        .context("Todoist refused the import request.")?;
    let mut body = Vec::new();
    (&mut response)
        .take((MAX_IMPORT_BYTES + 1) as u64)
        .read_to_end(&mut body)?;
    ensure!(
        body.len() <= MAX_IMPORT_BYTES,
        "The Todoist import is larger than 16 MB."
    );
    parse_snapshot(
        &serde_json::from_slice(&body).context("Todoist returned invalid import data.")?,
        today,
        zone,
    )
}

pub fn parse_snapshot(data: &Value, today: NaiveDate, zone: &str) -> Result<ImportPlan> {
    let mut out = ImportPlan::default();
    let mut project_index = HashMap::new();
    let mut section_names = HashMap::new();
    for project in array(data, "projects")? {
        if project["is_deleted"].as_bool() == Some(true) {
            continue;
        }
        let (Some(id), Some(name)) = (identifier(&project["id"]), project["name"].as_str()) else {
            out.skipped += 1;
            continue;
        };
        project_index.insert(id.clone(), out.projects.len());
        out.projects.push(ImportProject {
            key: format!("todoist:project:{id}"),
            name: name.into(),
            inbox: project["inbox_project"].as_bool() == Some(true),
            ..Default::default()
        });
    }
    for section in array(data, "sections")? {
        if section["is_deleted"].as_bool() == Some(true) {
            continue;
        }
        let (Some(id), Some(name), Some(project)) = (
            identifier(&section["id"]),
            section["name"].as_str(),
            identifier(&section["project_id"]).and_then(|id| project_index.get(&id).copied()),
        ) else {
            continue;
        };
        section_names.insert(id, name.to_string());
        out.projects[project].sections.push(name.into());
    }
    for task in array(data, "items")? {
        if task["is_deleted"].as_bool() == Some(true) {
            continue;
        }
        let (Some(id), Some(title), Some(project)) = (
            identifier(&task["id"]),
            task["content"].as_str(),
            identifier(&task["project_id"]).and_then(|id| project_index.get(&id).copied()),
        ) else {
            out.skipped += 1;
            continue;
        };
        let due_value = &task["due"];
        let date = due_value["datetime"]
            .as_str()
            .or_else(|| due_value["date"].as_str());
        let phrase = due_value["string"]
            .as_str()
            .filter(|_| due_value["is_recurring"].as_bool() == Some(true) || date.is_none());
        let task_zone = due_value["timezone"]
            .as_str()
            .filter(|name| name.parse::<chrono_tz::Tz>().is_ok())
            .unwrap_or(zone);
        let mut fields = TaskFields {
            title: title.into(),
            notes: task["description"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            // The Sync API uses 4 for p1, unlike CSV which uses 1 directly.
            priority: task["priority"]
                .as_u64()
                .filter(|p| (1..=4).contains(p))
                .map(|p| (5 - p) as u8),
            labels: task["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            completed_at: if task["checked"].as_bool() == Some(true) {
                Some(
                    task["completed_at"]
                        .as_str()
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map_or(0, |at| at.timestamp()),
                )
            } else {
                None
            },
            ..Default::default()
        };
        set_schedule(
            &mut fields,
            date,
            phrase,
            today,
            task_zone,
            &mut out.unparsed_dates,
        );
        out.projects[project].tasks.push(ImportTask {
            key: format!("todoist:task:{id}"),
            fields,
            parent: identifier(&task["parent_id"]).map(|id| format!("todoist:task:{id}")),
            section: identifier(&task["section_id"]).and_then(|id| section_names.get(&id).cloned()),
        });
    }
    Ok(out)
}

fn identifier(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_u64().map(|id| id.to_string()))
}
fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value[key]
        .as_array()
        .with_context(|| format!("Todoist did not include {key} in the snapshot."))
}

pub fn csv(input: &[u8], name: &str, today: NaiveDate, zone: &str) -> Result<ImportPlan> {
    ensure!(
        input.len() <= MAX_IMPORT_BYTES,
        "The CSV file is larger than 16 MB."
    );
    let input = input.strip_prefix(b"\xef\xbb\xbf").unwrap_or(input);
    let hash = format!("{:x}", Sha256::digest(input));
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(input);
    let headers = reader
        .headers()?
        .iter()
        .enumerate()
        .map(|(i, s)| (s.trim().to_ascii_uppercase(), i))
        .collect::<HashMap<_, _>>();
    ensure!(
        headers.contains_key("TYPE") && headers.contains_key("CONTENT"),
        "This is not a Todoist CSV export (TYPE and CONTENT required)."
    );
    let mut out = ImportPlan::default();
    let mut project = ImportProject {
        key: format!("todoist:csv:{hash}"),
        name: name.into(),
        ..Default::default()
    };
    let mut parents = Vec::<(usize, String)>::new();
    let mut section = None;
    for (i, record) in reader.records().enumerate() {
        let record = record?;
        let get = |column| {
            headers
                .get(column)
                .and_then(|i| record.get(*i))
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        match get("TYPE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "section" => {
                section = get("CONTENT").map(str::to_string);
                parents.clear();
                project.sections.extend(section.iter().cloned());
            }
            "task" => {
                let Some(content) = get("CONTENT") else {
                    out.skipped += 1;
                    continue;
                };
                let depth = get("INDENT")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(1)
                    .max(1);
                while parents.last().is_some_and(|(indent, _)| *indent >= depth) {
                    parents.pop();
                }
                let key = format!("todoist:csv:{hash}:{i}");
                let parent = parents.last().map(|(_, id)| id.clone());
                parents.push((depth, key.clone()));
                // Todoist's CSV uses inline @labels. Hide every non-label parse span so natural
                // words, "p1" or date-like text in the actual task title stay intact.
                let recognized = parse(content, today, Mode::Reminder, &[]);
                let to_keep = recognized
                    .spans
                    .iter()
                    .filter(|span| span.part != crate::quickadd::Part::Label)
                    .map(|span| span.range.clone())
                    .collect::<Vec<_>>();
                let labels = parse(content, today, Mode::Reminder, &to_keep);
                let mut field_labels = labels.labels;
                if let Some(explicit) = get("LABELS") {
                    field_labels.extend(
                        explicit
                            .split(',')
                            .map(str::trim)
                            .filter(|label| !label.is_empty())
                            .map(str::to_string),
                    );
                }
                let mut fields = TaskFields {
                    title: if labels.title.trim().is_empty() {
                        content.into()
                    } else {
                        labels.title
                    },
                    notes: get("DESCRIPTION").map(str::to_string),
                    priority: get("PRIORITY")
                        .and_then(|x| x.parse::<u8>().ok())
                        .filter(|p| (1..=4).contains(p)),
                    labels: field_labels,
                    ..Default::default()
                };
                let zone = get("TIMEZONE")
                    .filter(|v| v.parse::<chrono_tz::Tz>().is_ok())
                    .unwrap_or(zone);
                set_schedule(
                    &mut fields,
                    get("DATE_TIME"),
                    get("DATE"),
                    today,
                    zone,
                    &mut out.unparsed_dates,
                );
                project.tasks.push(ImportTask {
                    key,
                    parent,
                    section: section.clone(),
                    fields,
                });
            }
            _ => out.skipped += 1,
        }
    }
    ensure!(
        !project.tasks.is_empty() || !project.sections.is_empty(),
        "No tasks or sections were found in this CSV."
    );
    out.projects.push(project);
    Ok(out)
}

fn set_schedule(
    fields: &mut TaskFields,
    date: Option<&str>,
    phrase: Option<&str>,
    today: NaiveDate,
    zone: &str,
    unparsed: &mut usize,
) {
    let mut normalized_due = date.and_then(|s| iso_due(s, zone));
    if let Some(s) = phrase {
        if let Some(iso) = iso_due(s, zone) {
            normalized_due = normalized_due.or(Some(iso));
        } else {
            let parsed = parse(s, today, Mode::Reminder, &[]);
            let intended_repeat = s.to_ascii_lowercase().starts_with("every");
            if parsed.title.is_empty()
                && (parsed.due().is_some() || parsed.repeat.is_some())
                && (!intended_repeat || parsed.repeat.is_some())
            {
                normalized_due = normalized_due.or_else(|| {
                    parsed.due().map(|mut due| {
                        if due.minute.is_some() {
                            due.tz = Some(zone.into());
                        }
                        due
                    })
                });
                fields.repeat = parsed.repeat;
            } else {
                let note = format!("Todoist schedule: {s}");
                fields.notes = Some(match fields.notes.take() {
                    Some(old) => format!("{old}\n\n{note}"),
                    None => note,
                });
                *unparsed += 1;
            }
        }
    }
    fields.due = normalized_due;
}

fn iso_due(s: &str, zone: &str) -> Option<Due> {
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(Due::on(date));
    }
    let zone = zone.parse::<chrono_tz::Tz>().ok()?;
    let date = if let Ok(date) = DateTime::parse_from_rfc3339(s) {
        date.with_timezone(&zone).naive_local()
    } else {
        ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
            .iter()
            .find_map(|format| NaiveDateTime::parse_from_str(s, format).ok())?
    };
    Some(Due {
        date: date.date(),
        minute: Some((date.hour() * 60 + date.minute()) as u16),
        tz: Some(zone.name().into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn api_snapshot_keeps_project_and_child_ids_and_uses_the_next_due_instance() {
        let data = serde_json::json!({
            "projects":[{"id":"p","name":"Operations"}],
            "sections":[{"id":"s","project_id":"p","name":"Open"}],
            "items":[
                {"id":"child","project_id":"p","section_id":"s","parent_id":"parent","content":"Scan","priority":4,
                    "labels":["ops"],"due":{"date":"2026-12-10","is_recurring":true,"string":"every weekday"}},
                {"id":"parent","project_id":"p","section_id":"s","content":"Prep","priority":1}
            ]
        });
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let parsed = parse_snapshot(&data, today, "America/Chicago").unwrap();
        let project = &parsed.projects[0];
        assert_eq!(project.name, "Operations");
        assert_eq!(project.sections, ["Open"]);
        assert_eq!(
            project.tasks[0].parent.as_ref(),
            Some(&project.tasks[1].key)
        );
        assert_eq!(
            project.tasks[0].fields.due.as_ref().unwrap().date,
            NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()
        );
        assert!(project.tasks[0].fields.repeat.is_some());
        assert_eq!(project.tasks[0].fields.labels, ["ops"]);
        assert_eq!(project.tasks[0].fields.priority, Some(1));
        assert_eq!(project.tasks[1].fields.priority, Some(4));
    }

    #[test]
    fn todoist_csv_preserves_fields_and_reports_unsupported_language() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let csv = "TYPE,CONTENT,DESCRIPTION,PRIORITY,INDENT,DATE,DATE_LANG\r\nsection,Work,,,,,\r\ntask,Call Friday @calls,\"two, lines\",1,1,every weekday,en\r\ntask,Détails,,3,2,tous les jours,fr\r\n";
        let imported = super::csv(csv.as_bytes(), "Life", day, "America/Chicago").unwrap();
        let p = &imported.projects[0];
        assert_eq!(p.sections, ["Work"]);
        assert_eq!(p.tasks[0].fields.title, "Call Friday");
        assert_eq!(p.tasks[0].fields.labels, ["calls"]);
        assert!(p.tasks[0].fields.repeat.is_some());
        assert_eq!(p.tasks[1].parent.as_ref(), Some(&p.tasks[0].key));
        assert_eq!(imported.unparsed_dates, 1);
        assert!(
            p.tasks[1]
                .fields
                .notes
                .as_deref()
                .unwrap()
                .contains("tous les jours")
        );
    }
}
