use super::{check_snapshot, every_truncation, files, fixtures};
use snail_core::mime::{self, Body, BodyPreference};
use snail_core::{html, newsletter};

fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixtures("odd-mail").join(name)).unwrap()
}

fn describe(raw: &[u8]) -> String {
    let mail = match mime::parse_raw(raw) {
        Ok(mail) => mail,
        Err(error) => return format!("error: {error}\n"),
    };
    let mut out = String::new();
    let mut line = |name: &str, value: Option<String>| {
        if let Some(value) = value {
            out.push_str(&format!("{name}: {value}\n"));
        }
    };
    let quoted = |text: &Option<String>| text.as_ref().map(|text| format!("{text:?}"));
    let people = |list: &[mime::Recipient]| {
        (!list.is_empty()).then(|| {
            list.iter()
                .map(|one| format!("{:?} <{}>", one.name.as_deref().unwrap_or(""), one.address))
                .collect::<Vec<_>>()
                .join(", ")
        })
    };
    line("subject", quoted(&mail.subject));
    line("from", quoted(&mail.from_name));
    line("address", quoted(&mail.from_addr));
    line("reply-to", people(&mail.reply_to));
    line("to", people(&mail.to));
    line("cc", people(&mail.cc));
    line("date", mail.date.map(|date| date.to_string()));
    line("message-id", mail.message_id.clone());
    line("in-reply-to", mail.in_reply_to.clone());
    line("references", mail.references.clone());
    line("preview", quoted(&mail.preview));
    line(
        "body",
        Some(match &mail.body {
            Body::Html(html) => format!("html {html:?}"),
            Body::Text(text) => format!("text {text:?}"),
            Body::None => "none".into(),
        }),
    );
    for (index, attachment) in mail.attachments.iter().enumerate() {
        let bytes = mime::attachment_bytes(raw, index).map(|bytes| bytes.len());
        line(
            "attachment",
            Some(format!(
                "{:?} {} {} bytes, {bytes:?} readable",
                attachment.filename.as_deref().unwrap_or("(no name)"),
                attachment.content_type.as_deref().unwrap_or("(no type)"),
                attachment.size
            )),
        );
    }
    for image in mime::inline_images(raw) {
        line(
            "inline",
            Some(format!("{} {} bytes", image.content_id, image.bytes.len())),
        );
    }
    if let Some(event) = mime::calendar_invite(raw) {
        line(
            "invite",
            Some(format!(
                "{:?} {:?} to {:?}, zone {:?}, at {:?}, status {:?}, rule {:?}",
                event.summary.unwrap_or_default(),
                event.start_utc,
                event.end_utc,
                event.tz,
                event.location.unwrap_or_default(),
                event.status,
                event.rrule
            )),
        );
        for attendee in event.attendees {
            line("attendee", Some(format!("{attendee:?}")));
        }
        line("join", event.conference_url);
    }
    out
}

#[test]
fn every_message_parses_to_its_snapshot() {
    let sections: Vec<(String, String)> = files("odd-mail")
        .iter()
        .map(|(name, bytes)| (name.clone(), describe(bytes)))
        .collect();
    check_snapshot("odd-mail.snap", &sections);
}

#[test]
fn nested_related_parts_give_one_body_and_every_picture() {
    let raw = read("related-nested.eml");
    let mail = mime::parse_raw(&raw).unwrap();
    assert!(matches!(&mail.body, Body::Html(html) if html.contains("<b>HTML</b>")));
    let plain = mime::parse_raw_with_preference(&raw, BodyPreference::Plain).unwrap();
    assert!(matches!(&plain.body, Body::Text(text) if text.contains("plain report")));
    let ids: Vec<String> = mime::inline_images(&raw)
        .into_iter()
        .map(|image| image.content_id)
        .collect();
    assert_eq!(ids, ["chart@inner", "logo@outer"]);
    let report = mail
        .attachments
        .iter()
        .position(|one| one.filename.as_deref() == Some("report.pdf"))
        .unwrap();
    assert!(
        mime::attachment_bytes(&raw, report)
            .unwrap()
            .starts_with(b"%PDF")
    );
}

/// Snail does not unpack `winmail.dat`, so the file itself must come out whole for a tool that
/// does.
#[test]
fn winmail_dat_is_an_attachment_with_its_bytes_intact() {
    for name in ["tnef-winmail.eml", "tnef-only.eml"] {
        let raw = read(name);
        let mail = mime::parse_raw(&raw).unwrap();
        assert_eq!(mail.attachments.len(), 1, "{name}");
        assert_eq!(
            mail.attachments[0].filename.as_deref(),
            Some("winmail.dat"),
            "{name}"
        );
        let bytes = mime::attachment_bytes(&raw, 0).unwrap();
        assert!(bytes.starts_with(&0x223e_9f78_u32.to_le_bytes()), "{name}");
        assert!(bytes.windows(9).any(|part| part == b"Attendees"), "{name}");
    }
}

#[test]
fn a_forwarded_message_stays_an_attachment() {
    for name in [
        "rfc822-attached.eml",
        "rfc822-base64.eml",
        "rfc822-bounce.eml",
    ] {
        let raw = read(name);
        let mail = mime::parse_raw(&raw).unwrap();
        assert_ne!(mail.subject.as_deref(), Some("The original"), "{name}");
        let shown = format!("{:?} {:?}", mail.body, mail.preview);
        assert!(!shown.contains("Inner body"), "{name}: {shown}");
        // Saved, it opens as the message it was.
        let saved = (0..mail.attachments.len())
            .filter_map(|index| mime::attachment_bytes(&raw, index))
            .filter_map(|bytes| mime::parse_raw(&bytes).ok())
            .find(|inner| inner.subject.as_deref() == Some("The original"));
        let inner = saved.unwrap_or_else(|| panic!("{name}: the original is not readable"));
        assert_eq!(inner.attachments.len(), 1, "{name}");
    }
}

#[test]
fn outlook_and_google_invitations_are_read() {
    // 14:00 in New York on 9 December 2025.
    let start = 1_765_306_800;
    for name in [
        "invite-outlook.eml",
        "invite-outlook-custom-zone.eml",
        "invite-outlook-series.eml",
        "invite-outlook-cancel.eml",
        "invite-google.eml",
    ] {
        let raw = read(name);
        let event = mime::calendar_invite(&raw).unwrap_or_else(|| panic!("{name}"));
        assert_eq!(event.start_utc, Some(start), "{name}");
        assert!(event.conference_url.is_some(), "{name}: no Join link");
        assert!(
            event
                .attendees
                .iter()
                .any(|one| one.email == "sam@example.net" && one.status == "needs-action"),
            "{name}: {:?}",
            event.attendees
        );
        // Accepting goes to the organizer, from an iTIP reply that parses again.
        let ics = event.raw_ical.as_deref().unwrap();
        let organizer = snail_core::ical::organizer_address(ics).unwrap();
        assert_eq!(organizer, "maya@example.com", "{name}");
        let reply = snail_core::ical::serialize_attendee_reply(
            &event,
            "sam@example.net",
            "accepted",
            &organizer,
        )
        .unwrap();
        let reply = snail_core::ical::parse_event_resource("reply", None, &reply).unwrap();
        assert_eq!(reply.ical_uid, event.ical_uid, "{name}");
        assert_eq!(reply.start_utc, Some(start), "{name}");
        assert_eq!(reply.attendees[0].status, "accepted", "{name}");
    }
    let cancelled = mime::calendar_invite(&read("invite-outlook-cancel.eml")).unwrap();
    assert_eq!(cancelled.status.as_deref(), Some("CANCELLED"));
}

#[test]
fn a_message_cut_off_anywhere_still_opens() {
    for (_, raw) in files("odd-mail") {
        every_truncation(&raw, |part| {
            if let Ok(mail) = mime::parse_raw(part) {
                for index in 0..mail.attachments.len() {
                    let _ = mime::attachment_bytes(part, index);
                }
            }
            let _ = mime::calendar_invite(part);
            let _ = mime::smtp_envelope(part);
            let _ = mime::without_bcc(part);
            let _ = newsletter::classify(part);
            let _ = snail_core::pgp_mime::envelope(part);
            let _ = snail_core::smime_mime::envelope(part);
        });
    }
}

// ----- very large and very deep ------------------------------------------------------------

#[test]
fn a_very_large_attachment_comes_out_whole() {
    use base64::Engine as _;
    let file: Vec<u8> = (0..24 * 1024 * 1024_u32)
        .map(|at| (at % 251) as u8)
        .collect();
    let mut raw = b"From: a@example.com\r\nSubject: Large\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nHere it is.\r\n--x\r\nContent-Type: application/zip; name=big.zip\r\nContent-Disposition: attachment; filename=big.zip\r\nContent-Transfer-Encoding: base64\r\n\r\n".to_vec();
    for line in base64::engine::general_purpose::STANDARD
        .encode(&file)
        .as_bytes()
        .chunks(76)
    {
        raw.extend_from_slice(line);
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"--x--\r\n");
    let mail = mime::parse_raw(&raw).unwrap();
    assert_eq!(mail.preview.as_deref(), Some("Here it is."));
    assert_eq!(mail.attachments[0].size, file.len());
    assert!(mime::attachment_bytes(&raw, 0).unwrap() == file);
}

#[test]
fn a_very_long_body_is_kept_and_its_index_text_is_capped() {
    let text = "All work and no play makes Jack a dull boy.\r\n".repeat(120_000);
    let raw = format!("From: a@example.com\r\nSubject: Long\r\n\r\n{text}");
    let mail = mime::parse_raw(raw.as_bytes()).unwrap();
    let plain = mail.plain.unwrap();
    assert!(plain.len() >= text.len() - 2);
    assert_eq!(
        mime::search_text(&plain).chars().count(),
        mime::SEARCH_TEXT_CHARS
    );
    assert_eq!(mail.preview.unwrap().chars().count(), mime::PREVIEW_CHARS);

    let page = format!(
        "From: a@example.com\r\nContent-Type: text/html\r\n\r\n{}",
        "<p>A paragraph with a <a href=\"https://example.com/\">link</a>.</p>".repeat(20_000)
    );
    let mail = mime::parse_raw(page.as_bytes()).unwrap();
    assert!(mail.preview.unwrap().starts_with("A paragraph"));
}

#[test]
fn thousands_of_parts_and_recipients_are_read() {
    let to: Vec<String> = (0..5_000).map(|n| format!("p{n}@example.com")).collect();
    let mut raw = format!(
        "From: a@example.com\r\nTo: {}\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n",
        to.join(",\r\n ")
    );
    for n in 0..5_000 {
        raw.push_str(&format!(
            "--x\r\nContent-Type: text/csv; name={n}.csv\r\nContent-Disposition: attachment; filename={n}.csv\r\n\r\n{n}\r\n"
        ));
    }
    raw.push_str("--x--\r\n");
    let mail = mime::parse_raw(raw.as_bytes()).unwrap();
    assert_eq!(mail.to.len(), 5_000);
    assert_eq!(mail.attachments.len(), 5_000);
    assert_eq!(
        mime::attachment_bytes(raw.as_bytes(), 4_999).unwrap(),
        b"4999"
    );
}

/// Nesting that a parser calling itself for each level could run out of stack on, which stops
/// the whole app: one such message would keep Snail from starting. The small stack stands in for
/// a worker thread's.
fn on_a_worker_stack(work: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(work)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deeply_nested_parts_do_not_exhaust_the_stack() {
    on_a_worker_stack(|| {
        let mut multipart = String::from("From: a@example.com\r\n");
        for n in 0..5_000 {
            multipart.push_str(&format!(
                "Content-Type: multipart/mixed; boundary=b{n}\r\n\r\n--b{n}\r\n"
            ));
        }
        multipart.push_str("Content-Type: text/plain\r\n\r\nThe bottom.\r\n");
        let _ = mime::parse_raw(multipart.as_bytes());
        let _ = mime::calendar_invite(multipart.as_bytes());

        let messages = "Content-Type: message/rfc822\r\n\r\n".repeat(5_000);
        let _ = mime::parse_raw(messages.as_bytes());
        let _ = mime::inline_images(messages.as_bytes());

        let encoded = format!(
            "Content-Type: message/rfc822\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{messages}"
        );
        assert_eq!(
            mime::parse_raw(encoded.as_bytes())
                .unwrap()
                .attachments
                .len(),
            1
        );
        assert!(mime::attachment_bytes(encoded.as_bytes(), 0).is_some());
        let _ = snail_core::pgp_mime::envelope(encoded.as_bytes());
        let _ = snail_core::pgp_mime::attached_public_keys(encoded.as_bytes());
        let _ = snail_core::smime_mime::envelope(encoded.as_bytes());
        let _ = mime::smtp_envelope(encoded.as_bytes());
        let _ = mime::draft_revision(encoded.as_bytes());

        let nested = format!(
            "{}{}",
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\n".repeat(20_000),
            "END:VEVENT\r\nEND:VCALENDAR\r\n".repeat(20_000)
        );
        let _ = snail_core::ical::parse_calendar_file(&nested);
        let _ = snail_core::ical::parse_event_resource("x", None, &nested);
    });
}

#[test]
fn deeply_nested_html_does_not_exhaust_the_stack() {
    on_a_worker_stack(|| {
        for tag in ["div", "b", "table><tr><td", "blockquote"] {
            let page = format!("{}deep", format!("<{tag}>").repeat(20_000));
            let document = html::sanitize_document(&page);
            assert!(document.plain_text.contains("deep"), "{tag}");
        }
    });
}
