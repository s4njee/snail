//! CardDAV on iCloud and on any other server. It uses the same DAV transport and bounded shard
//! redirects as CalDAV, with an independent service root. Only explicit contact creation ever
//! issues a PUT.

use anyhow::{Context, Result, ensure};
use calcard::vcard::{VCard, VCardParameterName, VCardParameterValue, VCardProperty, VCardValue};
use reqwest::Method;
use roxmltree::{Document, Node};
use sha2::{Digest, Sha256};

use super::{CalDavClient, WritePrecondition, propfind, report, status_error, trusted_redirect};
use crate::contacts::{Contact, ContactBatch, MAX_PHOTO_BYTES, email_key, field_text};

const ICLOUD_ROOT: &str = "https://contacts.icloud.com/";
const DAV: &str = "DAV:";
const CARD: &str = "urn:ietf:params:xml:ns:carddav";
const CS: &str = "http://calendarserver.org/ns/";
const MAX_XML: usize = 48 * 1024 * 1024;
const MAX_CONTACTS: usize = 30_000;

const DISCOVER_PRINCIPAL: &str = super::PRINCIPAL_BODY;
const DISCOVER_HOME: &str = r#"<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav" xmlns:cs="http://calendarserver.org/ns/"><d:prop><c:addressbook-home-set/><cs:default-addressbook-URL/></d:prop></d:propfind>"#;
const DISCOVER_BOOKS: &str = r#"<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/"><d:prop><d:resourcetype/><d:displayname/><d:current-user-privilege-set/><cs:getctag/></d:prop></d:propfind>"#;
const ALL_CARDS: &str = r#"<c:addressbook-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav"><d:prop><c:address-data/></d:prop><c:filter/></c:addressbook-query>"#;

pub struct DavContacts(CalDavClient);

/// The server answered and keeps no address book for this user.
#[derive(Debug)]
pub struct NoAddressBook;

impl std::fmt::Display for NoAddressBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The server has no address book for this user.")
    }
}

impl std::error::Error for NoAddressBook {}

struct Book {
    url: url::Url,
    name: Option<String>,
    create: Option<bool>,
    ctag: Option<String>,
    default: bool,
}

impl DavContacts {
    pub fn icloud(username: &str, app_password: &str) -> Result<Self> {
        Ok(Self(CalDavClient::with_root(
            username,
            app_password,
            ICLOUD_ROOT,
        )?))
    }

    /// The address books on the server `client` was made for.
    pub fn on_server(client: CalDavClient) -> Self {
        Self(client)
    }

    /// Whether the server keeps address books for this user.
    pub fn has_books(&self) -> Result<bool> {
        Ok(!self.books()?.is_empty())
    }

    fn xml(
        &self,
        method: Method,
        url: url::Url,
        depth: &str,
        body: &str,
    ) -> Result<(url::Url, String)> {
        use std::io::Read as _;
        let response = self.0.request(
            method,
            url,
            Some(depth),
            Some(body),
            Some("application/xml; charset=utf-8"),
            WritePrecondition::None,
        )?;
        if response.status().as_u16() != 207 {
            return Err(status_error(response));
        }
        let final_url = response.url().clone();
        let mut bytes = Vec::new();
        response.take(MAX_XML as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_XML,
            "The server returned too much contact data at once."
        );
        Ok((final_url, String::from_utf8(bytes)?))
    }

    /// Where this user's things are, by the principal `at` names.
    fn principal(&self, at: url::Url) -> Result<url::Url> {
        let (at, xml) = self.xml(propfind(), at, "0", DISCOVER_PRINCIPAL)?;
        let doc = multistatus(&xml)?;
        let principal = props(doc.root_element())
            .find_map(|p| href(child(p, DAV, "current-user-principal")?))
            .context("The server did not say where the contacts are.")?;
        resolve(&at, principal)
    }

    fn books(&self) -> Result<Vec<Book>> {
        let root = self.0.discovery_root.clone();
        // A path the user typed says where to look; a bare server has a well-known address
        // (RFC 6764), and some small servers answer at their root alone.
        let mut principal = Err(anyhow::anyhow!("no path was given"));
        if root.path() != "/" {
            principal = self.principal(root.clone());
        }
        if principal.is_err() {
            principal = self.principal(root.join("/.well-known/carddav")?);
        }
        let missing = principal.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<super::CalDavError>()
                .is_none_or(|error| matches!(error.status, 404 | 405 | 501))
        });
        if missing && root.path() == "/" {
            principal = self.principal(root);
        }
        let (at, xml) = self.xml(propfind(), principal?, "0", DISCOVER_HOME)?;
        let doc = multistatus(&xml)?;
        let homes: Vec<_> = props(doc.root_element())
            .filter_map(|p| child(p, CARD, "addressbook-home-set"))
            .flat_map(|home| {
                home.children()
                    .filter(|n| n.has_tag_name((DAV, "href")))
                    .filter_map(|n| n.text())
            })
            .collect();
        ensure!(
            homes.len() <= 32,
            "The server did not return a usable contacts home."
        );
        let default = props(doc.root_element())
            .find_map(|p| href(child(p, CS, "default-addressbook-URL")?))
            .and_then(|raw| resolve(&at, raw).ok());
        let mut books = Vec::<Book>::new();
        for home in homes {
            let (base, xml) = self.xml(propfind(), resolve(&at, home)?, "1", DISCOVER_BOOKS)?;
            for response in responses(multistatus(&xml)?.root_element()) {
                check_status(response)?;
                let properties: Vec<_> = response_props(response).collect();
                if !properties.iter().any(|p| {
                    child(*p, DAV, "resourcetype")
                        .and_then(|types| child(types, CARD, "addressbook"))
                        .is_some()
                }) {
                    continue;
                }
                let url = resolve(&base, href(response).context("Address book has no path.")?)?;
                if books.iter().any(|book| book.url == url) {
                    continue;
                }
                let text = |ns, property| {
                    properties
                        .iter()
                        .find_map(|p| child(*p, ns, property)?.text())
                        .map(str::to_owned)
                };
                let create = properties
                    .iter()
                    .find_map(|p| child(*p, DAV, "current-user-privilege-set"))
                    .map(|privileges| {
                        privileges.descendants().any(|n| {
                            n.has_tag_name((DAV, "bind"))
                                || n.has_tag_name((DAV, "write"))
                                || n.has_tag_name((DAV, "all"))
                        })
                    });
                books.push(Book {
                    default: default.as_ref().is_some_and(|d| {
                        d.path().trim_end_matches('/') == url.path().trim_end_matches('/')
                    }),
                    url,
                    name: text(DAV, "displayname"),
                    ctag: text(CS, "getctag"),
                    create,
                });
                ensure!(books.len() <= 128, "Too many address books.");
            }
        }
        books.sort_by(|a, b| a.url.as_str().cmp(b.url.as_str()));
        Ok(books)
    }

    pub fn pull(&self, previous: Option<&str>) -> Result<ContactBatch> {
        let books = self.books()?;
        // Not an empty batch: that would remove every contact over one odd answer.
        if books.is_empty() {
            return Err(NoAddressBook.into());
        }
        let cursor = book_cursor(&books);
        if cursor.is_some() && cursor.as_deref() == previous {
            return Ok(ContactBatch {
                cursor,
                ..Default::default()
            });
        }
        let mut contacts = Vec::new();
        let mut photo_bytes = 0usize;
        for book in books {
            let (at, xml) = self.xml(report(), book.url, "1", ALL_CARDS)?;
            for response in responses(multistatus(&xml)?.root_element()) {
                check_status(response)?;
                let path =
                    href(response).context("The server returned a contact without a path.")?;
                let data = response_props(response)
                    .find_map(|p| child(p, CARD, "address-data")?.text())
                    .context("The server did not return a complete address book.")?;
                let mut card = parse_card(resolve(&at, path)?.path().into(), data)?;
                photo_bytes += card.photo.as_ref().map_or(0, Vec::len);
                if photo_bytes > 32 * 1024 * 1024 {
                    card.photo = None;
                }
                contacts.push(card);
                ensure!(contacts.len() <= MAX_CONTACTS, "Too many contacts.");
            }
        }
        Ok(ContactBatch {
            full: true,
            cursor,
            contacts,
            ..Default::default()
        })
    }

    pub fn add(&self, address: &str, name: Option<&str>) -> Result<Contact> {
        let mut books = self.books()?;
        books.retain(|book| book.create != Some(false));
        books.sort_by_key(|book| {
            (
                !book.default,
                book.create != Some(true),
                !book
                    .name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("Contacts")),
            )
        });
        let mut collection = books
            .into_iter()
            .next()
            .context("The server did not report an address book Snail can add to.")?
            .url;
        let random = rand::random::<u128>();
        let uid = format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            random >> 96,
            (random >> 80) & 0xffff,
            ((random >> 64) & 0xfff) | 0x4000,
            ((random >> 48) & 0x3fff) | 0x8000,
            random & 0xffffffffffff
        );
        collection
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("The server returned an invalid address book path."))?
            .pop_if_empty()
            .push(&format!("{uid}.vcf"));
        let body = make_card(&uid, address, name)?;
        let response = self.0.request(
            Method::PUT,
            collection,
            None,
            Some(&body),
            Some("text/vcard; charset=utf-8"),
            WritePrecondition::Create,
        )?;
        if !response.status().is_success() {
            return Err(status_error(response));
        }
        parse_card(response.url().path().into(), &body)
    }
}

fn resolve(base: &url::Url, value: &str) -> Result<url::Url> {
    let url = base.join(value.trim())?;
    ensure!(
        trusted_redirect(base, &url) && url.username().is_empty() && url.password().is_none(),
        "The contacts server gave a location outside its own address."
    );
    Ok(url)
}

fn book_cursor(books: &[Book]) -> Option<String> {
    let mut digest = Sha256::new();
    for book in books {
        let tag = book.ctag.as_deref().filter(|tag| !tag.is_empty())?;
        for field in [book.url.path(), tag] {
            digest.update(field.len().to_be_bytes());
            digest.update(field.as_bytes());
        }
    }
    Some(format!("{:x}", digest.finalize()))
}

fn multistatus(xml: &str) -> Result<Document<'_>> {
    let doc = Document::parse(xml)?;
    ensure!(
        doc.root_element().has_tag_name((DAV, "multistatus")),
        "Invalid address book response."
    );
    Ok(doc)
}

fn child<'a, 'i>(node: Node<'a, 'i>, ns: &str, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|n| n.has_tag_name((ns, name)))
}
fn href<'a, 'i>(node: Node<'a, 'i>) -> Option<&'a str> {
    child(node, DAV, "href")?.text()
}
fn code(text: &str) -> Option<u16> {
    text.split_ascii_whitespace().nth(1)?.parse().ok()
}
fn check_status(node: Node<'_, '_>) -> Result<()> {
    if let Some(status) = child(node, DAV, "status").and_then(|n| n.text()) {
        ensure!(
            code(status).is_some_and(|code| (200..300).contains(&code)),
            "The server returned an incomplete address book."
        );
    }
    Ok(())
}
fn responses<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(|n| n.has_tag_name((DAV, "response")))
}
fn response_props<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(|n| n.has_tag_name((DAV, "propstat")))
        .filter(|n| {
            child(*n, DAV, "status")
                .and_then(|s| s.text())
                .and_then(code)
                .is_some_and(|s| (200..300).contains(&s))
        })
        .filter_map(|n| child(n, DAV, "prop"))
}
fn props<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    responses(node)
        .filter(|n| check_status(*n).is_ok())
        .flat_map(response_props)
}

/// One vCard as a contact. `id` is its address on the server. The text is untrusted (S3.3).
pub fn parse_card(id: String, source: &str) -> Result<Contact> {
    ensure!(
        source.len() <= 4 * 1024 * 1024,
        "That contact is too large."
    );
    let vcard = VCard::parse(source)
        .map_err(|_| anyhow::anyhow!("The server returned an invalid vCard."))?;
    let mut contact = Contact {
        remote_id: id,
        ..Default::default()
    };
    let mut emails = Vec::new();
    for property in vcard.entries {
        match property.name {
            VCardProperty::Fn if contact.name.is_none() => {
                contact.name = property
                    .values
                    .iter()
                    .filter_map(VCardValue::as_text)
                    .find_map(field_text);
            }
            VCardProperty::Email => {
                let preference = property
                    .parameters(&VCardParameterName::Pref)
                    .find_map(|value| match value {
                        VCardParameterValue::Integer(rank) => Some(*rank),
                        _ => None,
                    })
                    .or_else(|| {
                        property
                            .parameters(&VCardParameterName::Type)
                            .any(|value| {
                                value
                                    .as_text()
                                    .is_some_and(|text| text.eq_ignore_ascii_case("pref"))
                            })
                            .then_some(1)
                    })
                    .unwrap_or(u32::MAX);
                for text in property.values.iter().filter_map(VCardValue::as_text) {
                    let address = if text
                        .get(..7)
                        .is_some_and(|v| v.eq_ignore_ascii_case("mailto:"))
                    {
                        &text[7..]
                    } else {
                        text
                    };
                    emails.push((preference, address.to_owned()));
                }
            }
            VCardProperty::Tel => contact.phones.extend(
                property
                    .values
                    .iter()
                    .filter_map(VCardValue::as_text)
                    .map(|value| value.strip_prefix("tel:").unwrap_or(value).to_owned()),
            ),
            VCardProperty::Note if contact.note.is_none() => {
                contact.note = property
                    .values
                    .iter()
                    .find_map(VCardValue::as_text)
                    .map(str::to_owned);
            }
            VCardProperty::Photo if contact.photo.is_none() => {
                // A URI in a vCard is untrusted. Only embedded binary images are rendered.
                contact.photo = property.values.into_iter().find_map(|value| match value {
                    VCardValue::Binary(data) if data.data.len() <= MAX_PHOTO_BYTES => {
                        Some(data.data)
                    }
                    _ => None,
                });
            }
            _ => {}
        }
    }
    emails.sort_by_key(|(preference, _)| *preference);
    contact.emails = emails.into_iter().map(|(_, email)| email).collect();
    contact.normalize();
    Ok(contact)
}

fn make_card(uid: &str, address: &str, name: Option<&str>) -> Result<String> {
    ensure!(
        email_key(address).is_some(),
        "This is not a valid contact address."
    );
    fn escaped(value: &str) -> String {
        value
            .replace('\\', "\\\\")
            .replace(',', "\\,")
            .replace(';', "\\;")
    }
    // RFC vCard uses byte-based folding, without splitting a UTF-8 sequence.
    fn fold(line: &str, output: &mut String) {
        let mut size = 0;
        for ch in line.chars() {
            if size + ch.len_utf8() > 75 {
                output.push_str("\r\n ");
                size = 1;
            }
            output.push(ch);
            size += ch.len_utf8();
        }
        output.push_str("\r\n");
    }
    let name = name
        .and_then(field_text)
        .unwrap_or_else(|| address.trim().into());
    let name = escaped(&name);
    let mut output = "BEGIN:VCARD\r\nVERSION:3.0\r\n".to_string();
    for line in [
        format!("UID:{uid}"),
        format!("FN:{name}"),
        format!("N:;{name};;;"),
        format!("EMAIL;TYPE=INTERNET,PREF:{}", escaped(address.trim())),
    ] {
        fold(&line, &mut output);
    }
    output.push_str("END:VCARD\r\n");
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_reads_only_and_create_put_cannot_overwrite() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            sync::Mutex,
            time::{Duration, Instant},
        };
        let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
        endpoint.set_nonblocking(true).unwrap();
        let root = url::Url::parse(&format!("http://{}/", endpoint.local_addr().unwrap())).unwrap();
        const PR: &str =
            "<d:current-user-principal><d:href>/principal/</d:href></d:current-user-principal>";
        const HOME: &str =
            "<c:addressbook-home-set><d:href>/home/</d:href></c:addressbook-home-set>";
        const BOOK: &str = "<d:resourcetype><d:collection/><c:addressbook/></d:resourcetype><cs:getctag>one</cs:getctag><d:current-user-privilege-set><d:privilege><d:bind/></d:privilege></d:current-user-privilege-set>";
        const CARD: &str = "<c:address-data>BEGIN:VCARD
VERSION:3.0
FN:Ada
EMAIL:ada@example.test
END:VCARD
</c:address-data>";
        let mock = std::thread::spawn(move || {
            let mut traffic = Vec::new();
            for (href, property) in [
                ("/.well-known/carddav", PR),
                ("/principal/", HOME),
                ("/home/book/", BOOK),
                ("/home/book/a.vcf", CARD),
                ("/.well-known/carddav", PR),
                ("/principal/", HOME),
                ("/home/book/", BOOK),
                ("/.well-known/carddav", PR),
                ("/principal/", HOME),
                ("/home/book/", BOOK),
                ("", ""),
            ] {
                let start = Instant::now();
                let mut stream = loop {
                    match endpoint.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && start.elapsed() < Duration::from_secs(6) =>
                        {
                            std::thread::sleep(Duration::from_millis(5))
                        }
                        Err(error) => panic!("Missing fixture request: {error}"),
                    }
                };
                // macOS hands the listener's non-blocking mode on to what it accepts.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut headers = String::new();
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = size.trim().parse().unwrap();
                    }
                    headers.push_str(&line);
                }
                let mut request = vec![0; len];
                reader.read_exact(&mut request).unwrap();
                traffic.push((headers, String::from_utf8(request).unwrap()));
                let (status, response) = if href.is_empty() {
                    ("201 Created", String::new())
                } else {
                    (
                        "207 Multi-Status",
                        format!(
                            r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav" xmlns:cs="http://calendarserver.org/ns/"><d:response><d:href>{href}</d:href><d:propstat><d:prop>{property}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
                        ),
                    )
                };
                write!(stream,"HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",response.len()).unwrap();
            }
            traffic
        });
        // The production constructor requires HTTPS. This fake server exercises DAV methods only.
        let provider = DavContacts(CalDavClient {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(4))
                .build()
                .unwrap(),
            username: "fixture".into(),
            password: "test-password".into(),
            discovery_root: root.clone(),
            shard_root: Mutex::new(root),
        });
        let first = provider.pull(None).unwrap();
        assert!(first.full);
        assert_eq!(first.contacts[0].emails, ["ada@example.test"]);
        let no_change = provider.pull(first.cursor.as_deref()).unwrap();
        assert!(!no_change.full && no_change.contacts.is_empty());
        let added = provider
            .add("new@example.test", Some("New Contact"))
            .unwrap();
        assert!(added.remote_id.starts_with("/home/book/") && added.remote_id.ends_with(".vcf"));
        let traffic = mock.join().unwrap();
        assert!(
            traffic[..10]
                .iter()
                .all(|(headers, _)| headers.starts_with("PROPFIND ")
                    || headers.starts_with("REPORT "))
        );
        assert!(traffic[3].0.starts_with("REPORT /home/book/ "));
        assert!(traffic[3].1.contains("addressbook-query"));
        assert!(traffic[10].0.starts_with("PUT /home/book/"));
        assert!(
            traffic[10]
                .0
                .to_ascii_lowercase()
                .contains("if-none-match: *")
        );
        assert!(traffic[10].1.contains("FN:New Contact"));
    }

    #[test]
    fn addresses_phones_and_photos_are_read_without_remote_photo_requests() {
        let card = parse_card("/book/person.vcf".into(),concat!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\\, Example\r\n",
            "EMAIL:second@example.test\r\nitem1.EMAIL;TYPE=INTERNET,PREF:ada@example.test\r\n",
            "NOTE:Likes tea\\nand maths\r\nitem2.TEL;TYPE=HOME:tel:+1-555-0100\r\nPHOTO;VALUE=uri:https://example.test/pixel\r\n",
            "PHOTO;ENCODING=b:iVBORw0K\r\n Ggo=\r\nEND:VCARD\r\n",
        )).unwrap();
        assert_eq!(card.name.as_deref(), Some("Ada, Example"));
        assert_eq!(card.emails, ["ada@example.test", "second@example.test"]);
        assert_eq!(card.phones, ["+1-555-0100"]);
        assert_eq!(card.note.as_deref(), Some("Likes tea\nand maths"));
        assert!(card.photo.is_some());
    }

    #[test]
    fn new_card_escapes_values_and_preserves_utf8() {
        let name = format!("{}; New, Contact", "é".repeat(50));
        let raw = make_card("fixture", "ada@example.test", Some(&name)).unwrap();
        assert!(raw.lines().all(|line| line.len() <= 75));
        assert_eq!(parse_card("fixture".into(), &raw).unwrap().name, Some(name));
        assert!(
            make_card(
                "fixture",
                "ada@example.test\r\nTEL:calendar@example.test",
                None
            )
            .is_err()
        );
    }

    #[test]
    fn discovery_preserves_apple_shards_and_ignores_failed_or_lookalike_properties() {
        let root = url::Url::parse(ICLOUD_ROOT).unwrap();
        assert!(resolve(&root, "https://p42-contacts.icloud.com/account/contacts/").is_ok());
        for outside in [
            "https://p42-contacts.icloud.com.example.test/",
            "https://caldav.icloud.com/",
            "http://contacts.icloud.com/",
            "https://user@contacts.icloud.com/",
        ] {
            assert!(resolve(&root, outside).is_err());
        }
        let xml = r#"<m:multistatus xmlns:m="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav" xmlns:b="urn:wrong"><m:response><m:href>/p/</m:href>
            <m:propstat><m:prop><c:addressbook-home-set><m:href>/not-found/</m:href></c:addressbook-home-set></m:prop><m:status>HTTP/1.1 404 Not Found</m:status></m:propstat>
            <m:propstat><m:prop><b:addressbook-home-set><m:href>/wrong/</m:href></b:addressbook-home-set><c:addressbook-home-set><m:href>/addressbooks/</m:href></c:addressbook-home-set></m:prop><m:status>HTTP/1.1 200 OK</m:status></m:propstat>
            </m:response></m:multistatus>"#;
        let doc = multistatus(xml).unwrap();
        let homes: Vec<_> = props(doc.root_element())
            .filter_map(|p| href(child(p, CARD, "addressbook-home-set")?))
            .collect();
        assert_eq!(homes, ["/addressbooks/"]);
    }
}
