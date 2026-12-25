//! VTODO support for standards-based CalDAV servers. Apple Reminders is not CalDAV.

use super::*;
use crate::reminder_sync::{ProviderKind, RemoteTask, TaskFields, TaskList, TaskProvider, vtodo};

const QUERY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
 <d:prop><d:getetag/><c:calendar-data/></d:prop>
 <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VTODO"/></c:comp-filter></c:filter>
</c:calendar-query>"#;

impl CalDavClient {
    fn task_url(&self, href: &str) -> Result<Url> {
        let root = self.root();
        let url = root.join(href)?;
        anyhow::ensure!(
            !root
                .host_str()
                .is_some_and(|host| host == "icloud.com" || host.ends_with(".icloud.com")),
            "Apple Reminders does not support CalDAV."
        );
        anyhow::ensure!(
            root.origin() == url.origin()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "The task server returned a URL outside the connected account."
        );
        Ok(url)
    }

    fn in_task_collection(&self, list: &str, href: &str) -> Result<Url> {
        let collection = self.task_url(list)?;
        let resource = self.task_url(href)?;
        let prefix = format!("{}/", collection.path().trim_end_matches('/'));
        anyhow::ensure!(
            resource
                .path()
                .strip_prefix(&prefix)
                .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains('/')),
            "The task server returned a resource outside the linked collection."
        );
        Ok(resource)
    }

    fn read_task(&self, url: Url, expected_uid: &str) -> Result<RemoteTask> {
        let response = self.request(Method::GET, url, None, None, None, WritePrecondition::None)?;
        if !response.status().is_success() {
            return Err(status_error(response));
        }
        let href = response.url().to_string();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut body = String::new();
        std::io::Read::take(response, (crate::ical::MAX_ICAL_BYTES + 1) as u64)
            .read_to_string(&mut body)?;
        let task = single(href, etag, body)?;
        anyhow::ensure!(
            task.uid == expected_uid,
            "The task resource has a different UID."
        );
        Ok(task)
    }
}

use std::io::Read as _;
impl TaskProvider for CalDavClient {
    fn kind(&self) -> ProviderKind {
        ProviderKind::CalDav
    }

    fn lists(&self) -> Result<Vec<TaskList>> {
        self.task_url("/")?;
        let (resources, _) = self.discover_resources()?;
        resources
            .into_iter()
            .filter(|r| r.is_calendar && r.supports_vtodo && r.can_write)
            .map(|r| {
                let id = self.task_url(&r.href)?.to_string();
                Ok(TaskList {
                    id,
                    name: r.display_name.unwrap_or_else(|| r.href.clone()),
                })
            })
            .collect()
    }

    fn tasks(&self, list: &str) -> Result<Vec<RemoteTask>> {
        let collection = self.task_url(list)?;
        self.dav(report(), collection.clone(), "1", QUERY)?
            .responses
            .into_iter()
            .filter(|r| !r.href.is_empty())
            .filter_map(|r| {
                let item = match self.task_url(&r.href) {
                    Ok(item) => item,
                    Err(err) => return Some(Err(err)),
                };
                if item.path().trim_end_matches('/') == collection.path().trim_end_matches('/') {
                    return None;
                }
                if matches!(r.status, Some(404 | 410)) && r.calendar_data.is_none() {
                    return None;
                }
                if let Err(error) = self.in_task_collection(list, item.as_str()) {
                    return Some(Err(error));
                }
                let body = match r.calendar_data {
                    Some(body) => body,
                    None => {
                        return Some(Err(anyhow!(
                            "The task list returned a resource without data."
                        )));
                    }
                };
                Some(single(item.to_string(), r.etag, body))
            })
            .collect()
    }

    fn save(
        &self,
        list: &str,
        uid: &str,
        fields: &TaskFields,
        current: Option<&RemoteTask>,
    ) -> Result<RemoteTask> {
        let (url, precondition) = if let Some(current) = current {
            (
                self.in_task_collection(list, &current.id)?,
                WritePrecondition::Match(
                    current
                        .etag
                        .as_deref()
                        .context("The task server didn't supply an ETag.")?,
                ),
            )
        } else {
            let mut collection = self.task_url(list)?;
            // Retry the same filename if a connection ends before a response. Never overwrite
            // an existing object when attempting the first PUT.
            use sha2::{Digest, Sha256};
            collection
                .path_segments_mut()
                .map_err(|()| anyhow!("Invalid CalDAV collection"))?
                .pop_if_empty()
                .push(&format!("snail-{:x}.ics", Sha256::digest(uid.as_bytes())));
            (collection, WritePrecondition::Create)
        };
        let raw = vtodo::encode(
            uid,
            fields,
            current.and_then(|task| task.raw.as_deref()),
            chrono::Utc::now().timestamp(),
        )?;
        let response = self.request(
            Method::PUT,
            url.clone(),
            None,
            Some(&raw),
            Some("text/calendar; charset=utf-8"),
            precondition,
        )?;
        if response.status() == StatusCode::PRECONDITION_FAILED && current.is_none() {
            return self.read_task(url, uid);
        }
        if !response.status().is_success() {
            return Err(status_error(response));
        }
        let effective = self.in_task_collection(list, response.url().as_str())?;
        // HTTP permits a PUT validator only for bytes saved without transformation. Prefer
        // that version over a follow-up GET, which might already contain another client's edit.
        if let Some(etag) = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
        {
            return single(effective.to_string(), Some(etag.to_string()), raw);
        }
        self.read_task(effective, uid)
    }

    fn delete(&self, list: &str, current: &RemoteTask) -> Result<()> {
        let etag = current
            .etag
            .as_deref()
            .context("The task server didn't supply an ETag.")?;
        let response = self.request(
            Method::DELETE,
            self.in_task_collection(list, &current.id)?,
            None,
            None,
            None,
            WritePrecondition::Match(etag),
        )?;
        if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(status_error(response))
    }
}

fn single(id: String, etag: Option<String>, body: String) -> Result<RemoteTask> {
    anyhow::ensure!(
        body.len() <= crate::ical::MAX_ICAL_BYTES,
        "CalDAV returned an oversized VTODO."
    );
    let mut values = vtodo::parse(&body)?.into_iter();
    let (uid, fields) = values.next().context("A task resource had no VTODO.")?;
    anyhow::ensure!(
        values.next().is_none(),
        "A task resource includes more than one master VTODO."
    );
    Ok(RemoteTask {
        id,
        uid,
        etag,
        fields,
        raw: Some(body),
        read_only: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reminder_sync::wire::{Request, bind};

    #[test]
    fn discovery_finds_only_writable_vtodo_and_conflict_leaves_server_intact() {
        let (listener, base) = bind();
        let root = Url::parse(&format!("{base}/configured/")).unwrap();
        let client = CalDavClient {
            http: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            username: "test".into(),
            password: "fixture".into(),
            shard_root: Mutex::new(root.clone()),
            discovery_root: root,
        };
        let server = std::thread::spawn(move || {
            let start = r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">"#;
            let answer = |request: Request, inner: &str| {
                request.respond(
                    "207 Multi-Status",
                    "Content-Type: application/xml\r\n",
                    &format!("{start}{inner}</d:multistatus>"),
                );
            };
            let req = Request::next(&listener);
            assert_eq!(req.first, "PROPFIND /configured/ HTTP/1.1");
            answer(
                req,
                r#"<d:response><d:href>/configured/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/users/me/</d:href></d:current-user-principal></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
            );
            let req = Request::next(&listener);
            assert_eq!(req.first, "PROPFIND /users/me/ HTTP/1.1");
            answer(
                req,
                r#"<d:response><d:href>/users/me/</d:href><d:propstat><d:prop><c:calendar-home-set><d:href>/tasks/</d:href></c:calendar-home-set></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
            );
            let req = Request::next(&listener);
            assert_eq!(req.first, "PROPFIND /tasks/ HTTP/1.1");
            let collection = |name, component, privilege| {
                format!(
                    r#"<d:response><d:href>/tasks/{name}/</d:href>
                <d:propstat><d:prop><d:resourcetype><d:collection/><c:calendar/></d:resourcetype><d:displayname>{name}</d:displayname>
                <c:supported-calendar-component-set><c:comp name="{component}"/></c:supported-calendar-component-set>
                <d:current-user-privilege-set><d:privilege><d:{privilege}/></d:privilege></d:current-user-privilege-set></d:prop>
                <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#
                )
            };
            answer(
                req,
                &format!(
                    "{}{}{}",
                    collection("todo", "VTODO", "write"),
                    collection("event", "VEVENT", "write"),
                    collection("read", "VTODO", "read")
                ),
            );
            let req = Request::next(&listener);
            assert_eq!(req.first, "REPORT /tasks/todo/ HTTP/1.1");
            assert!(req.body.contains(r#"name="VTODO""#));
            let todo = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\nBEGIN:VTODO\r\nUID:abc\r\nDTSTAMP:20261204T070000Z\r\nSUMMARY:Home &amp; work\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
            answer(
                req,
                &format!(
                    "<d:response><d:href>/tasks/todo/opaque.ics</d:href><d:propstat><d:prop><d:getetag>&quot;original&quot;</d:getetag><c:calendar-data>{todo}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
                ),
            );
            let req = Request::next(&listener);
            assert_eq!(req.first, "PUT /tasks/todo/opaque.ics HTTP/1.1");
            assert!(req.headers.iter().any(|h| h == "if-match: \"original\""));
            assert!(req.body.contains("SUMMARY:Changed reminder"));
            req.respond("412 Precondition Failed", "", "");
        });
        let lists = client.lists().unwrap();
        assert_eq!(lists.len(), 1);
        let items = client.tasks(&lists[0].id).unwrap();
        assert_eq!(items[0].fields.title, "Home & work");
        let updated = TaskFields {
            title: "Changed reminder".into(),
            ..items[0].fields.clone()
        };
        let result = client
            .save(&lists[0].id, &items[0].uid, &updated, Some(&items[0]))
            .unwrap_err();
        assert_eq!(result.downcast_ref::<CalDavError>().unwrap().status, 412);
        server.join().unwrap();
    }

    /// backlogv2 S3.5: with no ETag to go by, an address that holds another event is left alone,
    /// and one that holds the right event is deleted only as it was just seen.
    #[test]
    fn deleting_without_an_etag_looks_at_the_address_first() {
        use crate::calendar::{CalendarEvent, CalendarInfo, CalendarProvider, CalendarWrite};
        let (listener, base) = bind();
        let root = Url::parse(&format!("{base}/work/")).unwrap();
        let client = CalDavClient {
            http: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            username: "test".into(),
            password: "fixture".into(),
            shard_root: Mutex::new(root.clone()),
            discovery_root: root.clone(),
        };
        let server = std::thread::spawn(move || {
            for uid in ["other", "mine"] {
                let req = Request::next(&listener);
                assert_eq!(req.first, "GET /work/1.ics HTTP/1.1");
                req.respond(
                    "200 OK",
                    "ETag: \"now\"\r\n",
                    &format!(
                        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
                         DTSTART:20261204T070000Z\r\nSUMMARY:Plan\r\nEND:VEVENT\r\n\
                         END:VCALENDAR\r\n"
                    ),
                );
            }
            let req = Request::next(&listener);
            assert_eq!(req.first, "DELETE /work/1.ics HTTP/1.1");
            assert!(req.headers.iter().any(|h| h == "if-match: \"now\""));
            req.respond("204 No Content", "", "");
        });
        let write = CalendarWrite::Delete {
            calendar: CalendarInfo {
                href: Some(root.to_string()),
                ..Default::default()
            },
            event: CalendarEvent {
                href: Some(format!("{root}1.ics")),
                ical_uid: Some("mine".into()),
                ..Default::default()
            },
            base_etag: None,
        };
        let refused = client.apply(std::slice::from_ref(&write)).unwrap_err();
        assert!(refused.to_string().contains("another event"), "{refused}");
        assert_eq!(client.apply(&[write]).unwrap().len(), 1);
        server.join().unwrap();
    }
}
