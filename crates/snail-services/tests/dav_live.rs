//! CalDAV and CardDAV against a real server (backlogv2 S8.1 to S8.3). `scripts/caldav-test/run.sh` starts a
//! throwaway Radicale and runs these; they write to the account they are given.
use std::sync::Arc;

use snail_core::calendar::{
    CalendarCursor, CalendarEvent, CalendarInfo, CalendarProvider, CalendarWrite, EventChange,
    WriteOutcome,
};
use snail_core::ical::serialize_event;
use snail_core::providers::caldav::CalDavClient;
use snail_core::reminder_sync::{TaskFields, TaskProvider};
use snail_core::store::Store;
use snail_services::auth::AccountStore;
use snail_services::pinned_tls::UntrustedCertificate;
use snail_services::secrets::MemoryStore;
use snail_services::{caldav_account, calendar_management, contacts};

/// An account on the test server, with its self-signed certificate trusted.
fn connect() -> (Arc<AccountStore>, i64, CalDavClient) {
    let server = std::env::var("SNAIL_TEST_DAV").expect("run scripts/caldav-test/run.sh");
    let store = Store::open_in_memory().unwrap();
    let accounts = Arc::new(AccountStore::new(store, Arc::new(MemoryStore::default())));
    let found = caldav_account::connect(&accounts, &server, "me", "secret", None, 1)
        .unwrap_err()
        .downcast::<UntrustedCertificate>()
        .unwrap();
    let account = caldav_account::connect(
        &accounts,
        &server,
        "me",
        "secret",
        Some(found.certificate),
        1,
    )
    .unwrap();
    let client = caldav_account::client(&accounts, &account.address).unwrap();
    (accounts, account.account_id, client)
}

fn listed(client: &CalDavClient, remote_id: &str) -> CalendarInfo {
    let batch = client.discover_calendars(None).unwrap();
    batch
        .calendars
        .into_iter()
        .find(|calendar| calendar.remote_id == remote_id)
        .expect("the calendar is listed")
}

fn put(client: &CalDavClient, calendar: &CalendarInfo, event: &CalendarEvent) -> WriteOutcome {
    let mut event = event.clone();
    event.raw_ical = Some(serialize_event(&event).unwrap());
    client
        .apply(&[CalendarWrite::Put {
            calendar: calendar.clone(),
            base_etag: event.etag.clone(),
            event,
        }])
        .unwrap()
        .remove(0)
}

#[test]
#[ignore = "needs scripts/caldav-test/run.sh"]
fn a_calendar_is_made_renamed_and_recoloured_on_the_server() {
    let (accounts, account, client) = connect();
    let store = accounts.store();
    let id = calendar_management::create(&accounts, account, "Trips & <more>", 2, 2).unwrap();
    let row = store.calendar_by_id(id).unwrap().unwrap();
    assert_eq!(row.info.name.as_deref(), Some("Trips & <more>"));
    assert!(!row.info.read_only);

    // A name kept only here gives way once the server has the new one.
    store.rename_calendar(id, "Mine").unwrap();
    let refused = calendar_management::edit(&accounts, id, Some("Travel"), Some(3)).unwrap();
    assert_eq!(refused, None);
    let row = store.calendar_by_id(id).unwrap().unwrap();
    assert_eq!(row.info.name.as_deref(), Some("Travel"));
    let seen = listed(&client, &row.info.remote_id);
    assert_eq!(seen.name.as_deref(), Some("Travel"));
    let colour = seen.color.unwrap();
    assert_eq!(snail_core::calendar::nearest_swatch(&colour), Some(3));
}

#[test]
#[ignore = "needs scripts/caldav-test/run.sh"]
fn events_come_and_go_and_a_second_writer_is_noticed() {
    let (_, _, client) = connect();
    let made = client.create_calendar("Events", "#1765c2").unwrap();
    let event = CalendarEvent {
        remote_id: "local-1".into(),
        ical_uid: Some("snail-live-1@example.test".into()),
        summary: Some("Dentist, with a comma".into()),
        location: Some("Main Street".into()),
        start_utc: Some(1_798_106_400),
        end_utc: Some(1_798_110_000),
        rrule: Some("FREQ=WEEKLY;COUNT=3".into()),
        ..Default::default()
    };
    let WriteOutcome::Applied(saved) = put(&client, &made, &event) else {
        panic!("not saved")
    };

    let calendar = listed(&client, &made.remote_id);
    let first = client
        .sync_calendar(&calendar, &CalendarCursor::default())
        .unwrap();
    let [EventChange::Upsert(pulled)] = &first.changes[..] else {
        panic!("{:?}", first.changes)
    };
    assert_eq!(pulled.summary, event.summary);
    assert_eq!(pulled.start_utc, event.start_utc);
    assert_eq!(pulled.rrule, event.rrule);

    // Someone else changes it; the copy with the old tag is refused, not written over.
    let mut theirs = (**pulled).clone();
    theirs.summary = Some("Moved by the other computer".into());
    assert!(matches!(
        put(&client, &calendar, &theirs),
        WriteOutcome::Applied(_)
    ));
    let mut mine = (**pulled).clone();
    mine.summary = Some("Mine".into());
    let WriteOutcome::Conflict { server, .. } = put(&client, &calendar, &mine) else {
        panic!("the older copy was written")
    };
    let server = server.unwrap();
    assert_eq!(server.summary, theirs.summary);

    // Only what changed comes back, and then the deletion.
    let cursor = CalendarCursor {
        sync_token: first.next_sync_token,
        ctag: first.next_ctag,
        etags: vec![(
            pulled.href.clone().unwrap(),
            pulled.etag.clone().unwrap_or_default(),
        )],
    };
    let calendar = listed(&client, &made.remote_id);
    let second = client.sync_calendar(&calendar, &cursor).unwrap();
    assert!(
        matches!(&second.changes[..], [EventChange::Upsert(event)] if event.summary == theirs.summary),
        "{:?}",
        second.changes
    );
    let deleted = client
        .apply(&[CalendarWrite::Delete {
            calendar: calendar.clone(),
            base_etag: server.etag.clone(),
            event: *server,
        }])
        .unwrap();
    assert!(matches!(deleted[..], [WriteOutcome::Deleted(_)]));
    let calendar = listed(&client, &made.remote_id);
    let third = client
        .sync_calendar(
            &calendar,
            &CalendarCursor {
                sync_token: second.next_sync_token,
                ctag: second.next_ctag,
                ..cursor
            },
        )
        .unwrap();
    assert!(
        matches!(third.changes[..], [EventChange::Delete(_)]),
        "{:?} {saved:?}",
        third.changes
    );
}

#[test]
#[ignore = "needs scripts/caldav-test/run.sh"]
fn tasks_are_written_finished_and_deleted() {
    let (_, _, client) = connect();
    let lists = client.lists().unwrap();
    let list = lists.iter().find(|list| list.name == "Errands").unwrap();
    let fields = TaskFields {
        title: "Buy stamps".into(),
        notes: Some("Second class".into()),
        priority: Some(1),
        labels: vec!["post".into()],
        ..Default::default()
    };
    let made = client
        .save(&list.id, "snail-task-1", &fields, None)
        .unwrap();
    let read = client.tasks(&list.id).unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].fields, fields);
    let finished = TaskFields {
        completed_at: Some(1_798_106_400),
        ..fields.clone()
    };
    let saved = client
        .save(&list.id, "snail-task-1", &finished, Some(&read[0]))
        .unwrap();
    assert_eq!(client.tasks(&list.id).unwrap()[0].fields, finished);
    // The first copy is out of date now.
    assert!(
        client
            .save(&list.id, "snail-task-1", &fields, Some(&made))
            .is_err()
    );
    client.delete(&list.id, &saved).unwrap();
    assert!(client.tasks(&list.id).unwrap().is_empty());
}

#[test]
#[ignore = "needs scripts/caldav-test/run.sh"]
fn contacts_are_read_and_offered_to_mail_accounts() {
    let (accounts, account, _) = connect();
    let store = accounts.store();
    let mail = store
        .insert_account("imap", "me@example.test", None, 0)
        .unwrap();
    let rows = store.accounts().unwrap();
    let row = rows.iter().find(|row| row.id == account).unwrap();
    assert!(contacts::sync_account(&accounts, row, 10, true).unwrap());
    let ada = store.saved_contact(mail, "ada@example.test").unwrap();
    let ada = ada.unwrap();
    assert_eq!(ada.name.as_deref(), Some("Ada Lovelace"));
    assert_eq!(ada.note.as_deref(), Some("Likes tea"));

    contacts::add_contact(&accounts, row, "bob@example.test", Some("Bob")).unwrap();
    contacts::sync_account(&accounts, row, 20, true).unwrap();
    let (people, total) = store.address_book("", 10).unwrap();
    assert_eq!(total, 2, "{people:?}");
    assert!(people.iter().all(|person| person.account.is_some()));
}

#[test]
#[ignore = "needs scripts/caldav-test/run.sh"]
fn a_shared_series_survives_edits_of_single_days() {
    use snail_core::calendar::{CalendarAttendee, EventEditScope};
    use snail_core::ical::{
        caldav_event_removal, caldav_event_revision, expand_event_between, organizer,
        with_organizer, with_timezones,
    };
    const DAY: i64 = 86_400;
    /// 9:00 in Berlin on Thursday 25 March 2027. The clocks change on the fourth day.
    const START: i64 = 1_805_961_600;
    let (_, _, client) = connect();
    let made = client.create_calendar("Shared", "#1765c2").unwrap();
    let calendar = listed(&client, &made.remote_id);
    let send = |event: &CalendarEvent| {
        let write = CalendarWrite::Put {
            calendar: calendar.clone(),
            base_etag: event.etag.clone(),
            event: event.clone(),
        };
        match client.apply(&[write]).unwrap().remove(0) {
            WriteOutcome::Applied(event) => *event,
            other => panic!("{other:?}"),
        }
    };
    let mut event = CalendarEvent {
        remote_id: "local-2".into(),
        ical_uid: Some("snail-live-2@example.test".into()),
        summary: Some("Stand-up".into()),
        description: Some("Room 2\nBring notes".into()),
        start_utc: Some(START),
        end_utc: Some(START + 1800),
        tz: Some("Europe/Berlin".into()),
        rrule: Some("FREQ=DAILY;COUNT=6".into()),
        attendees: vec![CalendarAttendee {
            email: "ann@example.test".into(),
            display_name: Some("Ann, from sales".into()),
            role: "optional".into(),
            status: "needs-action".into(),
            is_self: false,
        }],
        ..Default::default()
    };
    let text = with_organizer(
        &serialize_event(&event).unwrap(),
        ("me@example.test", Some("Me")),
    )
    .unwrap();
    event.raw_ical = Some(with_timezones(&text).unwrap());
    let saved = send(&event);

    let mut form = saved.clone();
    form.start_utc = Some(START + DAY + 3600);
    form.end_utc = Some(START + DAY + 5400);
    form.summary = Some("Later".into());
    let edited = caldav_event_revision(&saved, START + DAY, &form, EventEditScope::This)
        .unwrap()
        .master
        .unwrap();
    let saved = send(&edited);
    // The day after the clocks went forward is an hour earlier in UTC.
    let gone = START + 4 * DAY - 3600;
    let saved = send(&caldav_event_removal(&saved, gone, EventEditScope::This).unwrap());

    let pulled = client
        .sync_calendar(&calendar, &CalendarCursor::default())
        .unwrap();
    let [EventChange::Upsert(pulled)] = &pulled.changes[..] else {
        panic!("{:?}", pulled.changes)
    };
    assert_eq!(pulled.ical_uid, saved.ical_uid);
    assert_eq!(pulled.description, event.description);
    assert_eq!(pulled.attendees, event.attendees);
    let raw = pulled.raw_ical.as_deref().unwrap();
    assert_eq!(organizer(raw).unwrap().0, "me@example.test");
    let days: Vec<_> = expand_event_between(pulled, START, START + 10 * DAY)
        .unwrap()
        .into_iter()
        .map(|one| {
            (
                one.start_utc - START,
                one.changed.and_then(|one| one.summary),
            )
        })
        .collect();
    assert_eq!(
        days,
        [
            (0, None),
            (DAY + 3600, Some("Later".into())),
            (2 * DAY, None),
            (3 * DAY - 3600, None),
            (5 * DAY - 3600, None),
        ]
    );
}
