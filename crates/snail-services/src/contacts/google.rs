//! Google People provider. Pagination and sync tokens belong to one contact-only field mask.

use std::{collections::HashSet, io::Read as _, time::Duration};

use anyhow::{Context, Result, ensure};
use reqwest::blocking::{Client, Response};
use serde::Deserialize;
use snail_core::contacts::{Contact, ContactBatch, MAX_PHOTO_BYTES, email_key};
use url::Url;

const ROOT: &str = "https://people.googleapis.com/";
const FIELDS: &str = "metadata,names,emailAddresses,phoneNumbers,photos";
const MAX_PAGE: usize = 8 * 1024 * 1024;

pub(super) struct GoogleContacts {
    http: Client,
    root: Url,
    token: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Page {
    connections: Vec<Person>,
    next_page_token: Option<String>,
    next_sync_token: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Person {
    resource_name: String,
    metadata: PersonMetadata,
    names: Vec<Name>,
    email_addresses: Vec<Value>,
    phone_numbers: Vec<Value>,
    photos: Vec<Photo>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PersonMetadata {
    deleted: bool,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct FieldMetadata {
    primary: bool,
}
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Name {
    display_name: String,
    metadata: FieldMetadata,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Value {
    value: String,
    metadata: FieldMetadata,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Photo {
    url: String,
    default: bool,
    metadata: FieldMetadata,
}

impl GoogleContacts {
    pub(super) fn new(token: String) -> Result<Self> {
        Ok(Self {
            http: client()?,
            root: Url::parse(ROOT)?,
            token,
        })
    }

    pub(super) fn pull(&self, cursor: Option<&str>) -> Result<ContactBatch> {
        match self.pull_with(cursor)? {
            Some(batch) => Ok(batch),
            None => self
                .pull_with(None)?
                .context("Google rejected a fresh contacts sync."),
        }
    }

    fn pull_with(&self, cursor: Option<&str>) -> Result<Option<ContactBatch>> {
        let mut page_token = None::<String>;
        let mut tokens_seen = HashSet::new();
        let mut batch = ContactBatch {
            full: cursor.is_none(),
            ..Default::default()
        };
        let mut photos = 0usize;
        for _ in 0..100 {
            let mut url = self.root.join("v1/people/me/connections")?;
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("personFields", FIELDS)
                    .append_pair("sources", "READ_SOURCE_TYPE_CONTACT")
                    .append_pair("pageSize", "500")
                    .append_pair("requestSyncToken", "true");
                if let Some(cursor) = cursor {
                    query.append_pair("syncToken", cursor);
                }
                if let Some(page) = page_token.as_deref() {
                    query.append_pair("pageToken", page);
                }
            }
            let response = self.http.get(url).bearer_auth(&self.token).send()?;
            if response.status().as_u16() == 410 && cursor.is_some() {
                return Ok(None); // A Google sync token expires; start over without touching the cache.
            }
            let page: Page = read_json(response)?;
            for person in page.connections {
                ensure!(
                    person.resource_name.starts_with("people/")
                        && person.resource_name.len() > 7
                        && person.resource_name.len() <= 2048,
                    "Google returned a contact without an ID."
                );
                if person.metadata.deleted {
                    batch.deleted.push(person.resource_name);
                } else {
                    let photo = if photos < 32 * 1024 * 1024 {
                        self.photo(&person.photos)
                    } else {
                        None
                    };
                    photos += photo.as_ref().map_or(0, Vec::len);
                    batch.contacts.push(person.into_contact(photo));
                }
                ensure!(
                    batch.contacts.len() + batch.deleted.len() <= 30_000,
                    "Too many Google contacts."
                );
            }
            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) => {
                    ensure!(
                        next.len() <= 8192 && tokens_seen.insert(next.clone()),
                        "Google repeated a contacts page."
                    );
                    page_token = Some(next);
                }
                None => {
                    batch.cursor = Some(
                        page.next_sync_token
                            .filter(|t| !t.is_empty() && t.len() <= 8192)
                            .context("Google did not return a contacts sync token.")?,
                    );
                    return Ok(Some(batch));
                }
            }
        }
        anyhow::bail!("Too many Google contacts pages.")
    }

    pub(super) fn add(&self, address: &str, name: Option<&str>) -> Result<Contact> {
        ensure!(
            email_key(address).is_some(),
            "This is not a valid contact address."
        );
        let address = address.trim();
        let mut body = serde_json::json!({ "emailAddresses": [{"value":address}] });
        if let Some(name) = name.and_then(snail_core::contacts::field_text) {
            body["names"] = serde_json::json!([{"unstructuredName":name}]);
        }
        let mut url = self.root.join("v1/people:createContact")?;
        url.query_pairs_mut().append_pair("personFields", FIELDS);
        let response = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .json(&body)
            .send()?;
        let person: Person = read_json(response)?;
        ensure!(
            person.resource_name.starts_with("people/") && person.resource_name.len() > 7,
            "Google created the contact but did not return its ID. Sync contacts before trying again."
        );
        // Create may not echo the contact fields immediately, but an ID confirms it succeeded.
        let mut contact = person.into_contact(None);
        if contact.emails.is_empty() {
            contact.emails.push(address.into());
        }
        if contact.name.is_none() {
            contact.name = name.and_then(snail_core::contacts::field_text);
        }
        Ok(contact)
    }

    fn photo(&self, photos: &[Photo]) -> Option<Vec<u8>> {
        let mut choices = photos
            .iter()
            .filter(|photo| !photo.default)
            .collect::<Vec<_>>();
        choices.sort_by_key(|photo| !photo.metadata.primary);
        let mut url = choices
            .into_iter()
            .find_map(|photo| photo_url(&photo.url))?;
        if !url.query_pairs().any(|(key, _)| key == "sz") {
            url.query_pairs_mut().append_pair("sz", "96");
        }
        // Do not send an account token, cookies or referrer to the avatar host.
        let response = self
            .http
            .get(url)
            .timeout(Duration::from_secs(4))
            .send()
            .ok()?
            .error_for_status()
            .ok()?;
        if response
            .content_length()
            .is_some_and(|size| size > MAX_PHOTO_BYTES as u64)
        {
            return None;
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_PHOTO_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= MAX_PHOTO_BYTES).then_some(bytes)
    }
}

pub(super) fn client() -> Result<Client> {
    Ok(snail_core::proxy::http()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .timeout(Duration::from_secs(15))
        .build()?)
}

fn photo_url(source: &str) -> Option<Url> {
    let url = Url::parse(source).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            host,
            "lh3.googleusercontent.com"
                | "lh4.googleusercontent.com"
                | "lh5.googleusercontent.com"
                | "lh6.googleusercontent.com"
                | "people.googleusercontent.com"
                | "photos.peopleapi.google.com"
        ))
    .then_some(url)
}

fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T> {
    let status = response.status();
    ensure!(
        status.is_success(),
        match status.as_u16() {
            401 | 403 =>
                "Google Contacts refused access. Check the People API setup and reconnect Contacts.",
            429 => "Google Contacts is rate-limited. Snail will retry.",
            404 => "The Google People API was not found.",
            _ => "Google Contacts did not complete the request.",
        }
    );
    let mut bytes = Vec::new();
    response.take(MAX_PAGE as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_PAGE,
        "Google returned too much contact data in one page."
    );
    Ok(serde_json::from_slice(&bytes)?)
}

impl Person {
    fn into_contact(mut self, photo: Option<Vec<u8>>) -> Contact {
        self.names.sort_by_key(|value| !value.metadata.primary);
        self.email_addresses
            .sort_by_key(|value| !value.metadata.primary);
        self.phone_numbers
            .sort_by_key(|value| !value.metadata.primary);
        let mut contact = Contact {
            note: None,
            remote_id: self.resource_name,
            name: self
                .names
                .into_iter()
                .map(|name| name.display_name)
                .find(|value| !value.trim().is_empty()),
            emails: self
                .email_addresses
                .into_iter()
                .map(|value| value.value)
                .collect(),
            phones: self
                .phone_numbers
                .into_iter()
                .map(|value| value.value)
                .collect(),
            photo,
        };
        contact.normalize();
        contact
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    fn fixture(
        pages: &'static [(u16, &'static str)],
    ) -> (GoogleContacts, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for &(status, body) in pages {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    request.push_str(&line);
                }
                let mut input = vec![0; length];
                reader.read_exact(&mut input).unwrap();
                request.push_str(&String::from_utf8(input).unwrap());
                requests.push(request);
                write!(stream,"HTTP/1.1 {status} Status\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap()
            }
            requests
        });
        (
            GoogleContacts {
                http: client().unwrap(),
                root,
                token: "fixture-token".into(),
            },
            worker,
        )
    }

    #[test]
    fn paginates_with_a_stable_mask_and_maps_tombstones() {
        let (provider, wire) = fixture(&[
            (
                200,
                r#"{"connections":[{"resourceName":"people/a","names":[{"displayName":"A"}],"emailAddresses":[{"value":"a@example.test"}]}],"nextPageToken":"next"}"#,
            ),
            (
                200,
                r#"{"connections":[{"resourceName":"people/b","metadata":{"deleted":true}}],"nextSyncToken":"final"}"#,
            ),
        ]);
        let batch = provider.pull(Some("previous")).unwrap();
        assert_eq!(batch.cursor.as_deref(), Some("final"));
        assert!(!batch.full);
        assert_eq!(batch.contacts[0].name.as_deref(), Some("A"));
        assert_eq!(batch.deleted, ["people/b"]);
        let requests = wire.join().unwrap();
        assert!(requests.iter().all(|r| r.contains("syncToken=previous")
            && r.contains("sources=READ_SOURCE_TYPE_CONTACT")
            && r.contains("personFields=metadata%2Cnames")));
        assert!(requests[1].contains("pageToken=next"));
    }

    #[test]
    fn expired_token_restarts_and_create_posts_only_name_and_address() {
        let (provider, wire) = fixture(&[
            (410, "{}"),
            (200, r#"{"nextSyncToken":"fresh"}"#),
            (200, r#"{"resourceName":"people/new"}"#),
        ]);
        let batch = provider.pull(Some("expired")).unwrap();
        assert!(batch.full);
        assert_eq!(batch.cursor.as_deref(), Some("fresh"));
        let result = provider
            .add("new@example.test", Some("New Contact"))
            .unwrap();
        assert_eq!(result.emails, ["new@example.test"]);
        let requests = wire.join().unwrap();
        assert!(!requests[1].contains("syncToken="));
        assert!(requests[2].starts_with("POST /v1/people:createContact?"));
        assert!(requests[2].contains(r#""unstructuredName":"New Contact""#));
        assert!(!requests[2].contains("phoneNumbers\":"));
    }

    #[test]
    fn avatar_hosts_are_strict_and_https_only() {
        assert!(photo_url("https://lh3.googleusercontent.com/pic").is_some());
        assert!(photo_url("https://lh3.googleusercontent.com.evil.example/pic").is_none());
        assert!(photo_url("https://me@lh3.googleusercontent.com/pic").is_none());
        assert!(photo_url("http://lh3.googleusercontent.com/pic").is_none());
    }
}
