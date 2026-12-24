//! Mail triage is shown at once and told to the server later. Whatever is done, undone and sent
//! in between, both must end up the same (plan.md 17.8).

use snail_core::store::{NewMessage, ProviderRef, Store};
use snail_core::triage::{TriageAction, TriagePayload};
use std::collections::BTreeMap;

const FOLDERS: [&str; 4] = ["Inbox", "Work", "Archive", "Trash"];

struct Random(u64);

impl Random {
    fn below(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % below as u64) as usize
    }

    fn coin(&mut self) -> bool {
        self.below(2) == 0
    }
}

/// A message as the list shows it, or as the server has it.
#[derive(Clone, Debug, PartialEq)]
struct State {
    folder: String,
    unread: bool,
    flagged: bool,
    tagged: bool,
}

fn shown(store: &Store, message: i64, tag: i64) -> State {
    store
        .with_db(|conn| {
            Ok(conn.query_row(
                "SELECT b.name, m.unread, m.starred FROM message m
                 JOIN mailbox b ON b.id = m.mailbox_id WHERE m.id = ?1",
                [message],
                |row| {
                    Ok(State {
                        folder: row.get(0)?,
                        unread: row.get(1)?,
                        flagged: row.get(2)?,
                        tagged: false,
                    })
                },
            )?)
        })
        .map(|state| State {
            tagged: store
                .message_tags(&[message])
                .unwrap()
                .get(&message)
                .is_some_and(|tags| tags.iter().any(|found| found.id == tag)),
            ..state
        })
        .unwrap()
}

/// Which part of a message an action changes.
fn part(action: &TriageAction) -> usize {
    match action {
        TriageAction::MarkRead(_) => 0,
        TriageAction::MarkFlagged(_) => 1,
        TriageAction::Tag { .. } => 2,
        _ => 3,
    }
}

/// Send up to `limit` of the queued changes, in order.
fn send(
    store: &Store,
    server: &mut BTreeMap<i64, State>,
    folders: &BTreeMap<i64, String>,
    limit: usize,
) {
    for op in store.pending_ops(limit as u32).unwrap() {
        let payload = TriagePayload::from_json(op.payload_json.as_deref().unwrap()).unwrap();
        let state = server.get_mut(&op.target_id.unwrap()).unwrap();
        match payload.action {
            TriageAction::MarkRead(read) => state.unread = !read,
            TriageAction::MarkFlagged(flagged) => state.flagged = flagged,
            TriageAction::Tag { on, .. } => state.tagged = on,
            TriageAction::Archive => state.folder = "Archive".into(),
            TriageAction::Trash => state.folder = "Trash".into(),
            TriageAction::Move { mailbox } => state.folder = mailbox,
            TriageAction::MoveTo { target, .. } => state.folder = folders[&target].clone(),
            other => panic!("not used here: {other:?}"),
        }
        store.set_op_state(op.id, "done", None, 1).unwrap();
    }
}

#[test]
fn the_server_ends_up_with_what_the_list_shows() {
    let mut random = Random(0x5EED_0F1E);
    for round in 0..150 {
        let store = Store::open_in_memory().unwrap();
        let account = store.insert_account("imap", "me@x.test", None, 0).unwrap();
        let mut folders = BTreeMap::new();
        for name in FOLDERS {
            let id = store
                .ensure_mailbox(account, name, &name.to_lowercase())
                .unwrap();
            folders.insert(id, name.to_string());
        }
        let ids: Vec<i64> = folders.keys().copied().collect();
        let tag = store.ensure_tag(account, "todo").unwrap();
        let mut server = BTreeMap::new();
        for uid in 1..=2 {
            let message = store
                .insert_message(&NewMessage {
                    account_id: account,
                    mailbox_id: Some(ids[0]),
                    provider: Some(ProviderRef::Imap {
                        uid,
                        uidvalidity: 1,
                        modseq: None,
                    }),
                    unread: true,
                    ..Default::default()
                })
                .unwrap();
            server.insert(message, shown(&store, message, tag));
        }
        let messages: Vec<i64> = server.keys().copied().collect();

        // What was done to each part of each message, newest last, and what it was before.
        let mut done: BTreeMap<(i64, usize), Vec<(i64, State)>> = BTreeMap::new();
        let mut story = Vec::new();
        for step in 0..14 {
            let message = messages[random.below(messages.len())];
            match random.below(6) {
                0 => {
                    let limit = 1 + random.below(4);
                    send(&store, &mut server, &folders, limit);
                    story.push(format!("send {limit}"));
                }
                1 | 2 => {
                    let wanted = random.below(4);
                    let Some((op, before)) = done.get_mut(&(message, wanted)).and_then(Vec::pop)
                    else {
                        continue;
                    };
                    let mut expected = shown(&store, message, tag);
                    match wanted {
                        0 => expected.unread = before.unread,
                        1 => expected.flagged = before.flagged,
                        2 => expected.tagged = before.tagged,
                        _ => expected.folder = before.folder,
                    }
                    store.undo_triage(op, 1).unwrap();
                    story.push(format!("undo {op}"));
                    assert_eq!(
                        shown(&store, message, tag),
                        expected,
                        "undo changed something else, round {round}: {story:#?}"
                    );
                }
                _ => {
                    let action = match random.below(7) {
                        0 => TriageAction::Archive,
                        1 => TriageAction::Trash,
                        2 => TriageAction::MoveTo {
                            target: ids[random.below(ids.len())],
                            source: None,
                        },
                        3 | 4 => TriageAction::MarkRead(random.coin()),
                        5 => TriageAction::MarkFlagged(random.coin()),
                        _ => TriageAction::Tag {
                            tag,
                            on: random.coin(),
                        },
                    };
                    let before = shown(&store, message, tag);
                    let op = store
                        .apply_triage(message, &action, &format!("{step}"), 1)
                        .unwrap();
                    story.push(format!("{op}: {action:?} on {message}"));
                    done.entry((message, part(&action)))
                        .or_default()
                        .push((op, before));
                }
            }
        }
        send(&store, &mut server, &folders, 1000);
        for (message, state) in &server {
            assert_eq!(
                *state,
                shown(&store, *message, tag),
                "message {message}, round {round}: {story:#?}"
            );
        }
    }
}
