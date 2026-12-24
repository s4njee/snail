//! Schema v1 and the migrations that follow it (plan.md E2.1). One `CREATE TABLE IF NOT EXISTS`
//! batch plus a version row in `meta`, exactly as the reference project does it.
//!
//! Migrations are append-only: a new version is a new entry, never an edit to an old one, so a
//! store written by any past release can be walked forward. `migrate` can stop at a target version,
//! which is how the v1→v2 test builds a genuine v1 store.

use anyhow::{Context, Result};
use rusqlite::Connection;

/// `(name, sql)`, applied in order; index + 1 is the version it produces.
pub const MIGRATIONS: &[(&str, &str)] = &[
    ("v1", V1),
    ("v2", V2),
    ("v3", V3),
    ("v4", V4),
    ("v5", V5),
    ("v6", V6),
    ("v7", V7),
    ("v8", V8),
    ("v9", V9),
    ("v10", V10),
    ("v11", V11),
    ("v12", V12),
    ("v13", V13),
    ("v14", V14),
    ("v15", V15),
    ("v16", V16),
    ("v17", V17),
    ("v18", V18),
    ("v19", V19),
    ("v20", V20),
    ("v21", V21),
    ("v22", V22),
    ("v23", V23),
    ("v24", V24),
    ("v25", V25),
    ("v26", V26),
    ("v27", V27),
    ("v28", V28),
    ("v29", V29),
    ("v30", V30),
    ("v31", V31),
    ("v32", V32),
    ("v33", V33),
    ("v34", V34),
    ("v35", V35),
    ("v36", V36),
    ("v37", V37),
    ("v38", V38),
    ("v39", V39),
    ("v40", V40),
    ("v41", V41),
    ("v42", V42),
    ("v43", V43),
];

/// Migrations that rebuild a table other tables reference. SQLite cannot change a table
/// constraint in place, and dropping `message` with foreign keys on would cascade-delete every
/// attachment, part and label row, so these run with enforcement off and are checked afterwards
/// (SQLite's documented twelve-step table rebuild). `PRAGMA foreign_keys` is a no-op inside a
/// transaction, which is why this cannot simply live in the migration's SQL.
const FOREIGN_KEYS_OFF: &[&str] = &["v10"];

/// The version a fresh store ends at.
pub fn latest_version() -> u32 {
    MIGRATIONS.len() as u32
}

const V1: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS account (
    id           INTEGER PRIMARY KEY,
    kind         TEXT    NOT NULL,
    address      TEXT    NOT NULL,
    display_name TEXT,
    created_at   INTEGER NOT NULL,
    UNIQUE (kind, address)
);

CREATE TABLE IF NOT EXISTS identity (
    id           INTEGER PRIMARY KEY,
    account_id   INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    address      TEXT    NOT NULL,
    display_name TEXT,
    signature    TEXT,
    is_default   INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS mailbox (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    kind       TEXT    NOT NULL DEFAULT 'other',
    unread     INTEGER NOT NULL DEFAULT 0,
    total      INTEGER NOT NULL DEFAULT 0,
    uidvalidity INTEGER,
    UNIQUE (account_id, name)
);

CREATE TABLE IF NOT EXISTS thread (
    id                INTEGER PRIMARY KEY,
    account_id        INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    provider_thread_id TEXT,
    subject           TEXT,
    last_date         INTEGER
);

CREATE TABLE IF NOT EXISTS message (
    id                 INTEGER PRIMARY KEY,
    account_id         INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    mailbox_id         INTEGER REFERENCES mailbox(id) ON DELETE SET NULL,
    thread_id          INTEGER REFERENCES thread(id) ON DELETE SET NULL,
    -- provider identity lives here, never leaks upward (E2.2)
    provider           TEXT    NOT NULL,
    gmail_id           TEXT,
    gmail_thread_id    TEXT,
    gmail_history_id   INTEGER,
    imap_uid           INTEGER,
    imap_uidvalidity   INTEGER,
    imap_modseq        INTEGER,
    -- threading headers, stored for every account kind
    message_id         TEXT,
    in_reply_to        TEXT,
    references_header  TEXT,
    subject            TEXT,
    from_name          TEXT,
    from_addr          TEXT,
    to_json            TEXT,
    cc_json            TEXT,
    bcc_json           TEXT,
    date               INTEGER,
    internal_date      INTEGER,
    size               INTEGER,
    has_attachments    INTEGER NOT NULL DEFAULT 0,
    unread             INTEGER NOT NULL DEFAULT 1,
    starred            INTEGER NOT NULL DEFAULT 0,
    flagged            INTEGER NOT NULL DEFAULT 0,
    preview            TEXT,
    body_hash          TEXT,
    raw_hash           TEXT,
    labels_json        TEXT,
    UNIQUE (account_id, provider, gmail_id),
    UNIQUE (account_id, provider, imap_uidvalidity, imap_uid)
);

CREATE INDEX IF NOT EXISTS message_by_mailbox ON message (mailbox_id, date DESC);
CREATE INDEX IF NOT EXISTS message_by_thread ON message (thread_id, date);
CREATE INDEX IF NOT EXISTS message_by_message_id ON message (message_id);

CREATE TABLE IF NOT EXISTS message_part (
    id           INTEGER PRIMARY KEY,
    message_id   INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    content_type TEXT,
    filename     TEXT,
    disposition  TEXT,
    content_id   TEXT,
    size         INTEGER,
    hash         TEXT
);

CREATE TABLE IF NOT EXISTS attachment (
    id           INTEGER PRIMARY KEY,
    message_id   INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    filename     TEXT,
    content_type TEXT,
    size         INTEGER,
    content_id   TEXT,
    hash         TEXT
);

CREATE TABLE IF NOT EXISTS label (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    color      TEXT,
    UNIQUE (account_id, name)
);

CREATE TABLE IF NOT EXISTS message_label (
    message_id INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    label_id   INTEGER NOT NULL REFERENCES label(id) ON DELETE CASCADE,
    PRIMARY KEY (message_id, label_id)
);

-- Every local mutation is a row here, in the same transaction as the optimistic change (E2.5).
CREATE TABLE IF NOT EXISTS pending_op (
    id              INTEGER PRIMARY KEY,
    account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    target_kind     TEXT    NOT NULL,
    target_id       INTEGER,
    operation       TEXT    NOT NULL,
    payload_json    TEXT,
    idempotency_key TEXT    NOT NULL UNIQUE,
    attempts        INTEGER NOT NULL DEFAULT 0,
    state           TEXT    NOT NULL DEFAULT 'pending',
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS pending_op_by_state ON pending_op (state, created_at);

-- Per (account, kind, collection) cursor; every provider kind can invalidate its cursor and
-- every one of them has a first-class full-resync recovery (E2.6).
CREATE TABLE IF NOT EXISTS sync_state (
    account_id         INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    kind               TEXT    NOT NULL,
    collection         TEXT    NOT NULL DEFAULT '',
    cursor_json        TEXT,
    history_id         INTEGER,
    sync_token         TEXT,
    uidvalidity        INTEGER,
    highest_modseq     INTEGER,
    ctag               TEXT,
    full_resync_needed INTEGER NOT NULL DEFAULT 0,
    last_sync          INTEGER,
    PRIMARY KEY (account_id, kind, collection)
);

CREATE TABLE IF NOT EXISTS calendar (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    provider   TEXT    NOT NULL,
    remote_id  TEXT    NOT NULL,
    name       TEXT,
    color      TEXT,
    selected   INTEGER NOT NULL DEFAULT 1,
    read_only  INTEGER NOT NULL DEFAULT 0,
    UNIQUE (account_id, provider, remote_id)
);

CREATE TABLE IF NOT EXISTS event (
    id                INTEGER PRIMARY KEY,
    calendar_id       INTEGER NOT NULL REFERENCES calendar(id) ON DELETE CASCADE,
    remote_id         TEXT,
    href              TEXT,
    etag              TEXT,
    ical_uid          TEXT,
    recurring_event_id TEXT,
    original_start    TEXT,
    summary           TEXT,
    location          TEXT,
    description       TEXT,
    start_utc         INTEGER,
    end_utc           INTEGER,
    all_day           INTEGER NOT NULL DEFAULT 0,
    tz                TEXT,
    rrule             TEXT,
    rdate             TEXT,
    exdate            TEXT,
    status            TEXT,
    updated           INTEGER,
    sequence          INTEGER,
    UNIQUE (calendar_id, remote_id)
);

CREATE INDEX IF NOT EXISTS event_by_range ON event (start_utc, end_utc);

CREATE TABLE IF NOT EXISTS event_exception (
    id             INTEGER PRIMARY KEY,
    event_id       INTEGER NOT NULL REFERENCES event(id) ON DELETE CASCADE,
    original_start TEXT    NOT NULL,
    is_cancelled   INTEGER NOT NULL DEFAULT 0,
    start_utc      INTEGER,
    end_utc        INTEGER,
    summary        TEXT,
    UNIQUE (event_id, original_start)
);

CREATE TABLE IF NOT EXISTS reminder (
    id             INTEGER PRIMARY KEY,
    event_id       INTEGER NOT NULL REFERENCES event(id) ON DELETE CASCADE,
    minutes_before INTEGER,
    absolute_utc   INTEGER,
    fired          INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS task (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    title      TEXT    NOT NULL,
    notes      TEXT,
    due_utc    INTEGER,
    done       INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
"#;

/// v2 adds a covering index for the sender facet. FTS5 (E9.1) arrives as a later migration, where
/// it can be designed on its own; putting it in v2 tempts trigger-based maintenance that conflicts
/// with the foreign-key cascades v1 already relies on.
const V2: &str = r#"
CREATE INDEX IF NOT EXISTS message_by_from ON message (from_addr, date DESC);
"#;

/// v3 adds harvested contacts, for address autocomplete without any contacts API (E7.3).
const V3: &str = r#"
CREATE TABLE IF NOT EXISTS contact (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    address    TEXT    NOT NULL,
    name       TEXT,
    sent       INTEGER NOT NULL DEFAULT 0,
    received   INTEGER NOT NULL DEFAULT 0,
    last_seen  INTEGER,
    PRIMARY KEY (account_id, address)
);

CREATE INDEX IF NOT EXISTS contact_by_last_seen ON contact (account_id, last_seen DESC);
"#;

/// v4 adds full-text search (E9.1): a `body_text` column and an external-content FTS5 index over
/// subject, sender, recipients and body.
///
/// The delete trigger passes the old column values **explicitly**. That is the whole trick that
/// makes FTS5 coexist with v1's `ON DELETE CASCADE`: on a cascade the `message` row is already gone
/// when the trigger fires, so an external-content delete that tried to read it back would fail. The
/// values come from `old` instead.
const V4: &str = r#"
ALTER TABLE message ADD COLUMN body_text TEXT;

CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
    subject, from_name, from_addr, to_json, cc_json, body_text,
    content = 'message',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS message_fts_ai AFTER INSERT ON message BEGIN
    INSERT INTO message_fts (rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES (new.id, new.subject, new.from_name, new.from_addr, new.to_json, new.cc_json, new.body_text);
END;

CREATE TRIGGER IF NOT EXISTS message_fts_ad AFTER DELETE ON message BEGIN
    INSERT INTO message_fts (message_fts, rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES ('delete', old.id, old.subject, old.from_name, old.from_addr, old.to_json, old.cc_json, old.body_text);
END;

CREATE TRIGGER IF NOT EXISTS message_fts_au AFTER UPDATE OF subject, from_name, from_addr, to_json, cc_json, body_text ON message BEGIN
    INSERT INTO message_fts (message_fts, rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES ('delete', old.id, old.subject, old.from_name, old.from_addr, old.to_json, old.cc_json, old.body_text);
    INSERT INTO message_fts (rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES (new.id, new.subject, new.from_name, new.from_addr, new.to_json, new.cc_json, new.body_text);
END;

-- Index whatever is already on disk when this runs on an existing store (a no-op on a fresh one).
INSERT INTO message_fts (message_fts) VALUES ('rebuild');
"#;

/// v5 adds the provider-neutral calendar sync state required by E11. Server canonical bytes are
/// distinct from optimistic local serialization so CalDAV normalization and 412 conflicts cannot
/// silently clobber one side.
const V5: &str = r#"
ALTER TABLE calendar ADD COLUMN href TEXT;
ALTER TABLE calendar ADD COLUMN access_role TEXT;
ALTER TABLE calendar ADD COLUMN subscribed INTEGER NOT NULL DEFAULT 1;
ALTER TABLE calendar ADD COLUMN ctag TEXT;
ALTER TABLE calendar ADD COLUMN supports_sync_collection INTEGER NOT NULL DEFAULT 0;

ALTER TABLE event ADD COLUMN raw_ical TEXT;
ALTER TABLE event ADD COLUMN server_ical TEXT;
ALTER TABLE event ADD COLUMN conflict_json TEXT;

CREATE INDEX IF NOT EXISTS event_by_ical_uid ON event (ical_uid);
CREATE UNIQUE INDEX IF NOT EXISTS event_by_instance_identity
ON event (calendar_id, recurring_event_id, original_start)
WHERE recurring_event_id IS NOT NULL AND original_start IS NOT NULL;
"#;

/// v6 separates provider `selected` metadata from Snail's immediate per-calendar visibility toggle.
const V6: &str = r#"
ALTER TABLE calendar ADD COLUMN visible INTEGER NOT NULL DEFAULT 1;
CREATE INDEX IF NOT EXISTS event_by_calendar_range
ON event (calendar_id, start_utc, end_utc);
"#;

/// v7 makes the event editor's reminders, attendees, recurrence exceptions and local tasks durable.
/// Reminder delivery is normalized separately so a recurring event may fire once per occurrence
/// without the scheduler ever needing to mutate the reminder definition itself.
const V7: &str = r#"
ALTER TABLE reminder ADD COLUMN same_day_minute INTEGER;

CREATE TABLE IF NOT EXISTS reminder_delivery (
    reminder_id      INTEGER NOT NULL REFERENCES reminder(id) ON DELETE CASCADE,
    occurrence_start INTEGER NOT NULL,
    due_utc          INTEGER NOT NULL,
    fired_at         INTEGER,
    PRIMARY KEY (reminder_id, occurrence_start)
);
CREATE INDEX IF NOT EXISTS reminder_delivery_due
ON reminder_delivery (fired_at, due_utc);

CREATE TABLE IF NOT EXISTS attendee (
    id           INTEGER PRIMARY KEY,
    event_id     INTEGER NOT NULL REFERENCES event(id) ON DELETE CASCADE,
    email        TEXT    NOT NULL,
    display_name TEXT,
    role         TEXT    NOT NULL DEFAULT 'required',
    status       TEXT    NOT NULL DEFAULT 'needs-action',
    is_self      INTEGER NOT NULL DEFAULT 0,
    UNIQUE (event_id, email)
);

CREATE INDEX IF NOT EXISTS task_by_due ON task (due_utc, done);
"#;

/// v8 persists the RFC 6638 capability probe used to gate CalDAV RSVP writes.
const V8: &str = r#"
ALTER TABLE calendar ADD COLUMN supports_scheduling INTEGER NOT NULL DEFAULT 0;
"#;

/// v9 persists the per-mailbox choices made before an account's first full pull and later from
/// Settings → Accounts.
const V9: &str = r#"
ALTER TABLE mailbox ADD COLUMN sync_enabled INTEGER NOT NULL DEFAULT 1;
"#;

/// v10 keys an IMAP row by **(mailbox, UIDVALIDITY, UID)** instead of (account, UIDVALIDITY, UID)
/// (E4.13/E4.14). A UID is only unique within one mailbox, and iCloud creates its default folders
/// together, so two of them can share a UIDVALIDITY: the account-wide key would reject the second
/// folder's messages as duplicates. Rebuilt rather than altered, keeping every row id, so the
/// FTS index (external content keyed by rowid) and every child row stay valid.
///
/// It also adds `imap_mailbox`: the server folder the row's UID belongs to. After a local move the
/// row shows the destination while the server still holds the message at the source until the
/// move is pushed, so `mailbox_id` alone cannot say where to send a flag change (E4.19).
const V10: &str = r#"
CREATE TABLE message_v10 (
    id                 INTEGER PRIMARY KEY,
    account_id         INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    mailbox_id         INTEGER REFERENCES mailbox(id) ON DELETE SET NULL,
    thread_id          INTEGER REFERENCES thread(id) ON DELETE SET NULL,
    provider           TEXT    NOT NULL,
    gmail_id           TEXT,
    gmail_thread_id    TEXT,
    gmail_history_id   INTEGER,
    imap_uid           INTEGER,
    imap_uidvalidity   INTEGER,
    imap_modseq        INTEGER,
    imap_mailbox       TEXT,
    message_id         TEXT,
    in_reply_to        TEXT,
    references_header  TEXT,
    subject            TEXT,
    from_name          TEXT,
    from_addr          TEXT,
    to_json            TEXT,
    cc_json            TEXT,
    bcc_json           TEXT,
    date               INTEGER,
    internal_date      INTEGER,
    size               INTEGER,
    has_attachments    INTEGER NOT NULL DEFAULT 0,
    unread             INTEGER NOT NULL DEFAULT 1,
    starred            INTEGER NOT NULL DEFAULT 0,
    flagged            INTEGER NOT NULL DEFAULT 0,
    preview            TEXT,
    body_hash          TEXT,
    raw_hash           TEXT,
    labels_json        TEXT,
    body_text          TEXT,
    UNIQUE (account_id, provider, gmail_id),
    UNIQUE (mailbox_id, provider, imap_uidvalidity, imap_uid)
);

INSERT INTO message_v10 (
    id, account_id, mailbox_id, thread_id, provider, gmail_id, gmail_thread_id, gmail_history_id,
    imap_uid, imap_uidvalidity, imap_modseq, message_id, in_reply_to, references_header, subject,
    from_name, from_addr, to_json, cc_json, bcc_json, date, internal_date, size, has_attachments,
    unread, starred, flagged, preview, body_hash, raw_hash, labels_json, body_text
)
SELECT
    id, account_id, mailbox_id, thread_id, provider, gmail_id, gmail_thread_id, gmail_history_id,
    imap_uid, imap_uidvalidity, imap_modseq, message_id, in_reply_to, references_header, subject,
    from_name, from_addr, to_json, cc_json, bcc_json, date, internal_date, size, has_attachments,
    unread, starred, flagged, preview, body_hash, raw_hash, labels_json, body_text
FROM message;

UPDATE message_v10 SET imap_mailbox = (SELECT name FROM mailbox WHERE mailbox.id = message_v10.mailbox_id)
WHERE provider = 'imap';

DROP TABLE message;
ALTER TABLE message_v10 RENAME TO message;

CREATE INDEX IF NOT EXISTS message_by_mailbox ON message (mailbox_id, date DESC);
CREATE INDEX IF NOT EXISTS message_by_thread ON message (thread_id, date);
CREATE INDEX IF NOT EXISTS message_by_message_id ON message (message_id);
CREATE INDEX IF NOT EXISTS message_by_from ON message (from_addr, date DESC);

CREATE TRIGGER IF NOT EXISTS message_fts_ai AFTER INSERT ON message BEGIN
    INSERT INTO message_fts (rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES (new.id, new.subject, new.from_name, new.from_addr, new.to_json, new.cc_json, new.body_text);
END;

CREATE TRIGGER IF NOT EXISTS message_fts_ad AFTER DELETE ON message BEGIN
    INSERT INTO message_fts (message_fts, rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES ('delete', old.id, old.subject, old.from_name, old.from_addr, old.to_json, old.cc_json, old.body_text);
END;

CREATE TRIGGER IF NOT EXISTS message_fts_au AFTER UPDATE OF subject, from_name, from_addr, to_json, cc_json, body_text ON message BEGIN
    INSERT INTO message_fts (message_fts, rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES ('delete', old.id, old.subject, old.from_name, old.from_addr, old.to_json, old.cc_json, old.body_text);
    INSERT INTO message_fts (rowid, subject, from_name, from_addr, to_json, cc_json, body_text)
    VALUES (new.id, new.subject, new.from_name, new.from_addr, new.to_json, new.cc_json, new.body_text);
END;
"#;

/// v11 indexes message dates for browsing mail by month (E21.2): the month and day counts are
/// range counts on `date`, across All Mail or one account. (One mailbox already has
/// `message_by_mailbox`.)
const V11: &str = r#"
CREATE INDEX IF NOT EXISTS message_by_date ON message (date);
CREATE INDEX IF NOT EXISTS message_by_account_date ON message (account_id, date);
"#;

/// v12 adds Feeds (backlog-rss R1.2): folders, subscriptions with their fetch state, and items
/// with their own full-text index. Nothing in the mail tables changes. Item bodies live in the
/// content-addressed cache, like mail; the row keeps the hash and the plain text for search.
const V12: &str = r#"
CREATE TABLE IF NOT EXISTS feed_folder (
    id       INTEGER PRIMARY KEY,
    name     TEXT    NOT NULL UNIQUE,
    position INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS feed (
    id               INTEGER PRIMARY KEY,
    url              TEXT    NOT NULL UNIQUE,
    site_url         TEXT,
    title            TEXT,
    custom_title     TEXT,
    description      TEXT,
    icon_url         TEXT,
    folder_id        INTEGER REFERENCES feed_folder(id) ON DELETE SET NULL,
    refresh_minutes  INTEGER,
    load_images      INTEGER NOT NULL DEFAULT 1,
    retention_days   INTEGER,
    oldest_first     INTEGER NOT NULL DEFAULT 0,
    is_default       INTEGER NOT NULL DEFAULT 0,
    etag             TEXT,
    last_modified    TEXT,
    body_hash        TEXT,
    hints_json       TEXT,
    next_fetch_at    INTEGER NOT NULL DEFAULT 0,
    last_fetch_at    INTEGER,
    last_success_at  INTEGER,
    last_new_item_at INTEGER,
    error_count      INTEGER NOT NULL DEFAULT 0,
    unchanged_streak INTEGER NOT NULL DEFAULT 0,
    last_error       TEXT,
    http_status      INTEGER,
    dead             INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS feed_by_next_fetch ON feed (dead, next_fetch_at);

CREATE TABLE IF NOT EXISTS feed_item (
    id                 INTEGER PRIMARY KEY,
    feed_id            INTEGER NOT NULL REFERENCES feed(id) ON DELETE CASCADE,
    item_key           TEXT    NOT NULL,
    title              TEXT,
    author             TEXT,
    link               TEXT,
    published          INTEGER NOT NULL,
    updated            INTEGER,
    summary            TEXT,
    thumbnail_url      TEXT,
    content_hash       TEXT,
    body_text          TEXT,
    enclosures_json    TEXT,
    read               INTEGER NOT NULL DEFAULT 0,
    starred            INTEGER NOT NULL DEFAULT 0,
    updated_after_read INTEGER NOT NULL DEFAULT 0,
    read_at            INTEGER,
    fetched_at         INTEGER NOT NULL,
    -- The last fetch whose document still listed this item. Only items the feed has dropped are
    -- pruned, or a pruned item would come straight back as new on the next fetch.
    last_seen_at       INTEGER NOT NULL DEFAULT 0,
    UNIQUE (feed_id, item_key)
);
CREATE INDEX IF NOT EXISTS feed_item_by_feed ON feed_item (feed_id, published DESC);
CREATE INDEX IF NOT EXISTS feed_item_by_date ON feed_item (published DESC);
CREATE INDEX IF NOT EXISTS feed_item_unread ON feed_item (read, published DESC);
CREATE INDEX IF NOT EXISTS feed_item_starred ON feed_item (published DESC) WHERE starred = 1;
CREATE INDEX IF NOT EXISTS feed_item_by_content ON feed_item (content_hash);

CREATE VIRTUAL TABLE IF NOT EXISTS feed_item_fts USING fts5(
    title, author, body_text,
    content = 'feed_item',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS feed_item_fts_ai AFTER INSERT ON feed_item BEGIN
    INSERT INTO feed_item_fts (rowid, title, author, body_text)
    VALUES (new.id, new.title, new.author, new.body_text);
END;

CREATE TRIGGER IF NOT EXISTS feed_item_fts_ad AFTER DELETE ON feed_item BEGIN
    INSERT INTO feed_item_fts (feed_item_fts, rowid, title, author, body_text)
    VALUES ('delete', old.id, old.title, old.author, old.body_text);
END;

CREATE TRIGGER IF NOT EXISTS feed_item_fts_au AFTER UPDATE OF title, author, body_text ON feed_item BEGIN
    INSERT INTO feed_item_fts (feed_item_fts, rowid, title, author, body_text)
    VALUES ('delete', old.id, old.title, old.author, old.body_text);
    INSERT INTO feed_item_fts (rowid, title, author, body_text)
    VALUES (new.id, new.title, new.author, new.body_text);
END;

-- Default feeds the user removed (R2.7): never added again, even when the list changes.
CREATE TABLE IF NOT EXISTS feed_tombstone (
    url        TEXT    PRIMARY KEY,
    removed_at INTEGER NOT NULL
);
"#;

/// backlog-rss M2: full articles (R5), muted phrases (R6.2) and per-feed notifications (R7.1).
const V13: &str = r#"
ALTER TABLE feed ADD COLUMN full_article INTEGER NOT NULL DEFAULT 0;
ALTER TABLE feed ADD COLUMN notify INTEGER NOT NULL DEFAULT 0;

-- The extracted article, in the content cache, and how extraction went: 'ok', 'teaser' (only an
-- excerpt came back), 'failed' or 'blocked' (the link points at a private address).
ALTER TABLE feed_item ADD COLUMN full_hash TEXT;
ALTER TABLE feed_item ADD COLUMN full_state TEXT;
-- Hidden by a muted phrase. Lists and counts leave these out.
ALTER TABLE feed_item ADD COLUMN muted INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS feed_item_by_full ON feed_item (full_hash);

-- Muted phrases (R6.2): for every feed when `feed_id` is NULL. `action` is 'hide' or 'read'.
CREATE TABLE IF NOT EXISTS feed_mute (
    id         INTEGER PRIMARY KEY,
    feed_id    INTEGER REFERENCES feed(id) ON DELETE CASCADE,
    phrase     TEXT    NOT NULL,
    action     TEXT    NOT NULL DEFAULT 'hide',
    created_at INTEGER NOT NULL
);
"#;

const V14: &str = r#"
-- Newsletters in Mail (backlog-rss R9.1), read from each message's cached headers. One row per
-- message once looked at; `list_key` is NULL for mail that is not from a list.
CREATE TABLE IF NOT EXISTS message_list (
    message_id  INTEGER PRIMARY KEY REFERENCES message(id) ON DELETE CASCADE,
    list_key    TEXT,
    list_name   TEXT,
    -- `List-Unsubscribe` targets as JSON, and whether RFC 8058 one-click POST is offered.
    unsubscribe TEXT,
    one_click   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS message_list_by_key ON message_list (list_key)
    WHERE list_key IS NOT NULL;

-- A Feeds source backed by a newsletter's mail (R9.2): `url` is `mail:` and the list key.
-- `mail_through` is the newest message mirrored, so pruned items do not come back.
ALTER TABLE feed ADD COLUMN mail_list TEXT;
ALTER TABLE feed ADD COLUMN mail_archive INTEGER NOT NULL DEFAULT 0;
ALTER TABLE feed ADD COLUMN mail_through INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX IF NOT EXISTS feed_by_mail_list ON feed (mail_list)
    WHERE mail_list IS NOT NULL;
-- The message an item mirrors, and the triage op that archived it, so undo can put it back.
ALTER TABLE feed_item ADD COLUMN mail_message_id INTEGER;
ALTER TABLE feed_item ADD COLUMN mail_op INTEGER;

-- Podcast episodes (R8.2, R8.3), by enclosure URL: where playback stopped, and the downloaded
-- file in Snail's episode folder, if any.
CREATE TABLE IF NOT EXISTS episode (
    url           TEXT    PRIMARY KEY,
    item_id       INTEGER REFERENCES feed_item(id) ON DELETE SET NULL,
    file_name     TEXT,
    bytes         INTEGER NOT NULL DEFAULT 0,
    downloaded_at INTEGER,
    position_secs REAL    NOT NULL DEFAULT 0,
    duration_secs REAL,
    played_at     INTEGER,
    finished      INTEGER NOT NULL DEFAULT 0
);
"#;

/// v15: Calendar on its own (backlog-calendar C1). Local and subscribed calendars live on a
/// `kind = 'local'` account, like `.eml` imports. `swatch` picks one of the theme's calendar
/// colours (NULL: chosen by id); `display_name` renames a provider's calendar on this computer
/// only. A subscription is a read-only calendar refreshed from an ICS address.
const V15: &str = r#"
ALTER TABLE calendar ADD COLUMN swatch INTEGER;
ALTER TABLE calendar ADD COLUMN display_name TEXT;

CREATE TABLE IF NOT EXISTS calendar_subscription (
    calendar_id   INTEGER PRIMARY KEY REFERENCES calendar(id) ON DELETE CASCADE,
    url           TEXT    NOT NULL,
    etag          TEXT,
    last_modified TEXT,
    fetched_at    INTEGER,
    next_fetch_at INTEGER NOT NULL DEFAULT 0,
    refresh_secs  INTEGER,
    error         TEXT
);
"#;

/// v16 (backlog E20): mailbox totals and unread counts read from an index alone. Recounting reads
/// every row of a mailbox to see `unread`, and the complete-history download recounts after each
/// batch, so without this the download slowed as the mailbox grew (E20.11 measured 115 ms a
/// recount at 51k messages).
const V16: &str = r#"
CREATE INDEX IF NOT EXISTS message_by_mailbox_unread ON message (mailbox_id, unread);
"#;

/// v17 (backlog E23.4): the mail archive. Packs hold settled months of one account; frames and
/// entries say where each message's bytes are. `loose_cleared` records that the loose objects a
/// pack replaced were deleted, so a crash between commit and cleanup is finished on next start.
/// Packs are not cascaded from `account`: removing an account first rescues bytes another
/// account still shares, then deletes its packs itself.
const V17: &str = r#"
CREATE TABLE IF NOT EXISTS archive_pack (
    id             INTEGER PRIMARY KEY,
    account_id     INTEGER NOT NULL,
    month          TEXT    NOT NULL,
    path           TEXT    NOT NULL UNIQUE,
    codec          INTEGER NOT NULL,
    level          INTEGER NOT NULL,
    dict_id        INTEGER,
    frames         INTEGER NOT NULL,
    entries        INTEGER NOT NULL,
    bytes_logical  INTEGER NOT NULL,
    bytes_physical INTEGER NOT NULL,
    created_at     INTEGER NOT NULL,
    verified_at    INTEGER,
    loose_cleared  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS archive_pack_by_month ON archive_pack (account_id, month);

CREATE TABLE IF NOT EXISTS archive_frame (
    pack_id    INTEGER NOT NULL REFERENCES archive_pack(id) ON DELETE CASCADE,
    frame      INTEGER NOT NULL,
    offset     INTEGER NOT NULL,
    compressed INTEGER NOT NULL,
    logical    INTEGER NOT NULL,
    checksum   BLOB    NOT NULL,
    PRIMARY KEY (pack_id, frame)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS archive_entry (
    raw_hash TEXT    NOT NULL,
    pack_id  INTEGER NOT NULL REFERENCES archive_pack(id) ON DELETE CASCADE,
    frame    INTEGER NOT NULL,
    offset   INTEGER NOT NULL,
    length   INTEGER NOT NULL,
    PRIMARY KEY (raw_hash, pack_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS archive_entry_by_pack ON archive_entry (pack_id);

CREATE TABLE IF NOT EXISTS archive_tombstone (
    pack_id    INTEGER NOT NULL REFERENCES archive_pack(id) ON DELETE CASCADE,
    raw_hash   TEXT    NOT NULL,
    deleted_at INTEGER NOT NULL,
    PRIMARY KEY (pack_id, raw_hash)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS message_by_raw_hash ON message (raw_hash) WHERE raw_hash IS NOT NULL;
"#;

/// Lookups that ran once per imported message scanned a whole account, which made a complete
/// history download quadratic (found by the E20.11 500k benchmark): a Gmail thread by its id,
/// and a thread by an ancestor's Message-ID (IMAP threading).
const V18: &str = r#"
CREATE INDEX IF NOT EXISTS thread_by_provider_id ON thread (account_id, provider_thread_id);
CREATE INDEX IF NOT EXISTS message_by_account_message_id ON message (account_id, message_id);
"#;

/// v19 (backlog-calendar C3.1): reminders replace tasks. `reminder_item` (the name `reminder` is
/// event alerts') with projects, sections, sub-reminders, priority, labels, a floating due date
/// with an optional time and zone, duration, deadline, recurrence, alerts and links to a message
/// or an event. No account: reminders are the user's, not a provider's. Every `task` row moves
/// across with its id; a due time at local midnight was a date-only task, so it becomes one.
const V19: &str = r#"
CREATE TABLE IF NOT EXISTS project (
    id          INTEGER PRIMARY KEY,
    name        TEXT    NOT NULL,
    color       TEXT,
    parent_id   INTEGER REFERENCES project(id) ON DELETE SET NULL,
    sort_order  INTEGER NOT NULL DEFAULT 0,
    archived    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS section (
    id          INTEGER PRIMARY KEY,
    project_id  INTEGER NOT NULL REFERENCES project(id) ON DELETE CASCADE,
    name        TEXT    NOT NULL,
    sort_order  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS reminder_item (
    id                      INTEGER PRIMARY KEY,
    title                   TEXT    NOT NULL,
    notes                   TEXT,
    project_id              INTEGER REFERENCES project(id) ON DELETE SET NULL,
    section_id              INTEGER REFERENCES section(id) ON DELETE SET NULL,
    parent_id               INTEGER REFERENCES reminder_item(id) ON DELETE CASCADE,
    sort_order              INTEGER NOT NULL DEFAULT 0,
    priority                INTEGER NOT NULL DEFAULT 4,
    due_date                TEXT,
    due_minute              INTEGER,
    due_tz                  TEXT,
    duration_minutes        INTEGER,
    deadline                TEXT,
    rrule                   TEXT,
    repeat_from_completion  INTEGER NOT NULL DEFAULT 0,
    alerts                  TEXT,
    collapsed               INTEGER NOT NULL DEFAULT 0,
    completed_at            INTEGER,
    created_at              INTEGER NOT NULL,
    message_id              INTEGER REFERENCES message(id) ON DELETE SET NULL,
    message_key             TEXT,
    event_id                INTEGER REFERENCES event(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS reminder_by_due ON reminder_item (completed_at, due_date);
CREATE INDEX IF NOT EXISTS reminder_by_project ON reminder_item (project_id, section_id, sort_order);
CREATE INDEX IF NOT EXISTS reminder_by_parent ON reminder_item (parent_id);
CREATE INDEX IF NOT EXISTS reminder_by_message ON reminder_item (message_id);

CREATE TABLE IF NOT EXISTS reminder_label (
    reminder_id INTEGER NOT NULL REFERENCES reminder_item(id) ON DELETE CASCADE,
    label       TEXT    NOT NULL,
    PRIMARY KEY (reminder_id, label)
);

-- One row per completed occurrence of a recurring reminder (C4.5): completing never piles up
-- copies, but the history is kept.
CREATE TABLE IF NOT EXISTS reminder_completion (
    id           INTEGER PRIMARY KEY,
    reminder_id  INTEGER NOT NULL REFERENCES reminder_item(id) ON DELETE CASCADE,
    due_date     TEXT,
    completed_at INTEGER NOT NULL
);

INSERT INTO reminder_item (id, title, notes, sort_order, due_date, due_minute, completed_at,
                           created_at)
SELECT id, title, notes, id,
       CASE WHEN due_utc IS NULL THEN NULL ELSE date(due_utc, 'unixepoch', 'localtime') END,
       CASE WHEN due_utc IS NULL OR time(due_utc, 'unixepoch', 'localtime') = '00:00:00'
            THEN NULL
            ELSE CAST(strftime('%H', due_utc, 'unixepoch', 'localtime') AS INTEGER) * 60
                 + CAST(strftime('%M', due_utc, 'unixepoch', 'localtime') AS INTEGER) END,
       CASE WHEN done THEN created_at ELSE NULL END,
       created_at
FROM task;

DROP INDEX IF EXISTS task_by_due;
DROP TABLE IF EXISTS task;
"#;

/// The schema version currently recorded, or 0 for an empty store.
pub fn version(conn: &Connection) -> Result<u32> {
    use rusqlite::OptionalExtension as _;
    // On a fresh database the table itself is absent — that is version 0, not an error.
    let has_meta: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if has_meta.is_none() {
        return Ok(0);
    }
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|value| value.parse().ok()).unwrap_or(0))
}

/// v20 (backlog-calendar C2.2, C2.8): events are searchable by title, location, notes and the
/// people invited, and carry an optional colour of their own over the calendar's. `event_fts`
/// keeps its own copy of the text (attendees live in another table), kept current by triggers on
/// both tables; deleting an event cascades to its attendees, and whichever trigger runs last
/// finds no event row to copy back.
const V20: &str = r#"
ALTER TABLE event ADD COLUMN color TEXT;

CREATE VIRTUAL TABLE IF NOT EXISTS event_fts USING fts5(
    title, location, notes, people,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS event_fts_ai AFTER INSERT ON event BEGIN
    INSERT INTO event_fts (rowid, title, location, notes, people)
    VALUES (new.id, coalesce(new.summary, ''), coalesce(new.location, ''),
            coalesce(new.description, ''), '');
END;

CREATE TRIGGER IF NOT EXISTS event_fts_ad AFTER DELETE ON event BEGIN
    DELETE FROM event_fts WHERE rowid = old.id;
END;

CREATE TRIGGER IF NOT EXISTS event_fts_au AFTER UPDATE OF summary, location, description ON event
BEGIN
    UPDATE event_fts SET title = coalesce(new.summary, ''), location = coalesce(new.location, ''),
        notes = coalesce(new.description, '')
    WHERE rowid = new.id;
END;

CREATE TRIGGER IF NOT EXISTS event_fts_people_ai AFTER INSERT ON attendee BEGIN
    UPDATE event_fts SET people = (
        SELECT coalesce(group_concat(email || ' ' || coalesce(display_name, ''), ' '), '')
        FROM attendee WHERE event_id = new.event_id
    ) WHERE rowid = new.event_id;
END;

CREATE TRIGGER IF NOT EXISTS event_fts_people_ad AFTER DELETE ON attendee BEGIN
    UPDATE event_fts SET people = (
        SELECT coalesce(group_concat(email || ' ' || coalesce(display_name, ''), ' '), '')
        FROM attendee WHERE event_id = old.event_id
    ) WHERE rowid = old.event_id;
END;

INSERT INTO event_fts (rowid, title, location, notes, people)
SELECT e.id, coalesce(e.summary, ''), coalesce(e.location, ''), coalesce(e.description, ''),
       coalesce((SELECT group_concat(a.email || ' ' || coalesce(a.display_name, ''), ' ')
                 FROM attendee a WHERE a.event_id = e.id), '')
FROM event e;
"#;

const V21: &str = r#"
ALTER TABLE event ADD COLUMN provider_color TEXT;
ALTER TABLE event ADD COLUMN conference_url TEXT;
CREATE TRIGGER event_fts_people_au AFTER UPDATE OF display_name, email ON attendee BEGIN
    UPDATE event_fts SET people = (
        SELECT coalesce(group_concat(email || ' ' || coalesce(display_name, ''), ' '), '')
        FROM attendee WHERE event_id = new.event_id
    ) WHERE rowid = new.event_id;
END;
-- Pull existing Google events again to populate the new fields without deleting local overrides.
UPDATE sync_state SET sync_token = NULL WHERE kind = 'calendar:google';
UPDATE sync_state SET sync_token = NULL, last_sync = NULL WHERE kind = 'calendar-list:google';
"#;

const V22: &str = r#"
ALTER TABLE reminder_item ADD COLUMN event_occurrence_start INTEGER;
-- Undo may restore a reminder after another one is created. Never reuse its ID.
INSERT INTO meta (key, value)
SELECT 'reminder_last_id', coalesce(max(id), 0) FROM reminder_item;
INSERT INTO meta (key, value)
SELECT 'reminder_section_last_id', coalesce(max(id), 0) FROM section;
"#;

const V23: &str = r#"
ALTER TABLE reminder_item ADD COLUMN repeat_anchor TEXT;
ALTER TABLE reminder_item ADD COLUMN scheduled_date TEXT;
ALTER TABLE reminder_item ADD COLUMN occurrence_index INTEGER NOT NULL DEFAULT 0;
ALTER TABLE reminder_item ADD COLUMN repeat_minute INTEGER;
ALTER TABLE reminder_item ADD COLUMN repeat_tz TEXT;
ALTER TABLE reminder_item ADD COLUMN absolute_alerts TEXT;
ALTER TABLE reminder_item ADD COLUMN mute_default_alert INTEGER NOT NULL DEFAULT 0;

ALTER TABLE reminder_completion ADD COLUMN scheduled_date TEXT;
ALTER TABLE reminder_completion ADD COLUMN occurrence_index INTEGER NOT NULL DEFAULT 0;
ALTER TABLE reminder_completion ADD COLUMN due_minute INTEGER;
ALTER TABLE reminder_completion ADD COLUMN due_tz TEXT;
ALTER TABLE reminder_completion ADD COLUMN title TEXT;
ALTER TABLE reminder_completion ADD COLUMN notes TEXT;
ALTER TABLE reminder_completion ADD COLUMN final INTEGER NOT NULL DEFAULT 0;
CREATE INDEX reminder_completion_by_item ON reminder_completion (reminder_id, id);
CREATE INDEX reminder_completed_at ON reminder_completion (completed_at DESC, id DESC);

UPDATE reminder_completion AS c SET scheduled_date = c.due_date,
    occurrence_index = (SELECT count(*) FROM reminder_completion p WHERE p.reminder_id = c.reminder_id AND p.id < c.id),
    due_minute = (SELECT due_minute FROM reminder_item WHERE id = c.reminder_id),
    due_tz = (SELECT due_tz FROM reminder_item WHERE id = c.reminder_id),
    title = (SELECT title FROM reminder_item WHERE id = c.reminder_id),
    notes = (SELECT notes FROM reminder_item WHERE id = c.reminder_id);
UPDATE reminder_item AS r SET repeat_anchor = coalesce(
    (SELECT due_date FROM reminder_completion WHERE reminder_id = r.id ORDER BY id LIMIT 1), r.due_date),
    scheduled_date = r.due_date,
    repeat_minute = r.due_minute,
    repeat_tz = r.due_tz,
    occurrence_index = (SELECT count(*) FROM reminder_completion WHERE reminder_id = r.id)
WHERE r.rrule IS NOT NULL;

INSERT INTO reminder_completion (reminder_id, due_date, completed_at, scheduled_date, occurrence_index,
    due_minute, due_tz, title, notes, final)
SELECT id, due_date, completed_at, scheduled_date, occurrence_index, due_minute, due_tz, title, notes, 1
FROM reminder_item WHERE completed_at IS NOT NULL;
INSERT INTO meta (key, value) SELECT 'reminder_completion_last_id', coalesce(max(id), 0) FROM reminder_completion;

CREATE TABLE saved_reminder_filter (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    query TEXT NOT NULL
);

CREATE VIRTUAL TABLE reminder_item_fts USING fts5(title, notes, tokenize='unicode61 remove_diacritics 2');
INSERT INTO reminder_item_fts (rowid, title, notes) SELECT id, title, coalesce(notes, '') FROM reminder_item;
CREATE TRIGGER reminder_fts_insert AFTER INSERT ON reminder_item BEGIN
    INSERT INTO reminder_item_fts (rowid, title, notes) VALUES (new.id, new.title, coalesce(new.notes, ''));
END;
CREATE TRIGGER reminder_fts_update AFTER UPDATE OF title, notes ON reminder_item BEGIN
    UPDATE reminder_item_fts SET title = new.title, notes = coalesce(new.notes, '') WHERE rowid = new.id;
END;
CREATE TRIGGER reminder_fts_delete AFTER DELETE ON reminder_item BEGIN
    DELETE FROM reminder_item_fts WHERE rowid = old.id;
END;

-- Shares the event scheduler's polling, acknowledgement and late-wake rules. The event-delivery
-- table has an event-alert foreign key, so local reminder deliveries use their own ledger.
CREATE TABLE reminder_item_delivery (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    reminder_id INTEGER NOT NULL REFERENCES reminder_item(id) ON DELETE CASCADE,
    occurrence_key TEXT NOT NULL,
    alert_key TEXT NOT NULL,
    due_utc INTEGER NOT NULL,
    fired_at INTEGER,
    snoozed INTEGER NOT NULL DEFAULT 0,
    UNIQUE (reminder_id, occurrence_key, alert_key)
);
CREATE INDEX reminder_item_delivery_due ON reminder_item_delivery (fired_at, due_utc);
"#;

const V24: &str = r#"
ALTER TABLE calendar ADD COLUMN is_primary INTEGER NOT NULL DEFAULT 0;
-- Re-read discovery and refill ordinary Google event caches without wiping them.
UPDATE sync_state SET sync_token = NULL, last_sync = NULL WHERE kind = 'calendar-list:google';
UPDATE sync_state SET sync_token = NULL WHERE kind = 'calendar:google'
    AND collection NOT LIKE 'snail:google-birthdays:%';
"#;

const V25: &str = r#"
-- Completed history is a snapshot. Deleting the live reminder or its parent must not erase it.
ALTER TABLE reminder_completion RENAME TO reminder_completion_old;
CREATE TABLE reminder_completion (
    id INTEGER PRIMARY KEY,
    reminder_id INTEGER NOT NULL,
    due_date TEXT,
    completed_at INTEGER NOT NULL,
    scheduled_date TEXT,
    occurrence_index INTEGER NOT NULL DEFAULT 0,
    due_minute INTEGER,
    due_tz TEXT,
    title TEXT,
    notes TEXT,
    final INTEGER NOT NULL DEFAULT 0
);
INSERT INTO reminder_completion SELECT * FROM reminder_completion_old;
DROP TABLE reminder_completion_old;
CREATE INDEX reminder_completion_by_item ON reminder_completion (reminder_id, id);
CREATE INDEX reminder_completed_at ON reminder_completion (completed_at DESC, id DESC);
"#;

const V26: &str = r#"
CREATE TABLE reminder_time_block (
    reminder_id INTEGER NOT NULL REFERENCES reminder_item(id) ON DELETE CASCADE,
    occurrence INTEGER NOT NULL,
    event_id INTEGER NOT NULL UNIQUE REFERENCES event(id) ON DELETE CASCADE,
    PRIMARY KEY (reminder_id, occurrence)
);
CREATE TABLE day_plan (
    day TEXT PRIMARY KEY,
    notified INTEGER NOT NULL DEFAULT 0,
    opened INTEGER NOT NULL DEFAULT 0
);
"#;

const V27: &str = r#"
-- A planning marker, not the provider's Answered flag (which means a reply was sent).
CREATE TABLE message_reply_mark (
    message_id INTEGER PRIMARY KEY REFERENCES message(id) ON DELETE CASCADE
);
CREATE INDEX message_planning_date ON message (date) WHERE date IS NOT NULL;
"#;

// C6: provider bindings and import receipts. Local reminders still have no account ID.
const V28: &str = r#"
ALTER TABLE reminder_item ADD COLUMN sync_start_json TEXT;
CREATE TABLE reminder_import_project (
  source_key TEXT PRIMARY KEY,
  project_id INTEGER NOT NULL REFERENCES project(id) ON DELETE CASCADE
);
CREATE TABLE reminder_import_task (
  source_key TEXT PRIMARY KEY,
  reminder_id INTEGER NOT NULL REFERENCES reminder_item(id) ON DELETE CASCADE
);
CREATE TABLE reminder_sync_list (
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  project_id INTEGER NOT NULL UNIQUE REFERENCES project(id) ON DELETE CASCADE,
  remote_id TEXT NOT NULL,
  name TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  last_sync INTEGER,
  error TEXT,
  UNIQUE(account_id, remote_id)
);
CREATE TABLE reminder_sync_link (
  list_id INTEGER NOT NULL REFERENCES reminder_sync_list(id) ON DELETE CASCADE,
  reminder_id INTEGER NOT NULL,
  uid TEXT NOT NULL,
  remote_id TEXT,
  etag TEXT,
  baseline_json TEXT,
  conflict TEXT,
  resolution TEXT CHECK(resolution IN ('local','remote')),
  creating INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (list_id, reminder_id),
  UNIQUE (list_id, uid),
  UNIQUE (list_id, remote_id)
);
"#;

const V34: &str = r#"
ALTER TABLE draft_replica ADD COLUMN encryption TEXT;
"#;

const V35: &str = r#"
CREATE TABLE provider_contact (
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  remote_id TEXT NOT NULL,
  name TEXT,
  phones_json TEXT NOT NULL,
  photo BLOB,
  PRIMARY KEY (account_id, remote_id)
);
CREATE TABLE provider_contact_email (
  account_id INTEGER NOT NULL,
  remote_id TEXT NOT NULL,
  position INTEGER NOT NULL,
  address TEXT NOT NULL,
  address_key TEXT NOT NULL,
  PRIMARY KEY (account_id, remote_id, address_key),
  FOREIGN KEY (account_id, remote_id) REFERENCES provider_contact(account_id, remote_id) ON DELETE CASCADE
);
CREATE INDEX provider_contact_email_lookup
  ON provider_contact_email(account_id, address_key);
CREATE TABLE provider_contact_sync (
  account_id INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
  google_access TEXT CHECK(google_access IN ('read','create')),
  cursor TEXT,
  last_success INTEGER,
  last_attempt INTEGER,
  last_error TEXT
);
"#;

const V36: &str = r#"
CREATE TABLE desktop_search_entry (
  message_id INTEGER PRIMARY KEY REFERENCES message(id) ON DELETE CASCADE,
  token TEXT NOT NULL UNIQUE CHECK(length(token)=32)
);
"#;

const V37: &str = r#"
ALTER TABLE account ADD COLUMN mail_notifications INTEGER NOT NULL DEFAULT 1;
ALTER TABLE mailbox ADD COLUMN mail_notifications INTEGER;

-- Message rowids may be reused after deletion, so use a monotonic receive watermark.
CREATE TABLE mail_notification_arrival (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  message_id INTEGER NOT NULL UNIQUE REFERENCES message(id) ON DELETE CASCADE
);
CREATE INDEX mail_notification_arrival_account ON mail_notification_arrival(account_id,sequence);
CREATE TRIGGER record_mail_notification_arrival AFTER INSERT ON message
WHEN NEW.provider IN ('gmail','imap')
BEGIN
  INSERT INTO mail_notification_arrival(account_id,message_id) VALUES(NEW.account_id,NEW.id);
END;

-- Native toasts can outlive a message or the process. Mutating actions use a single-use token,
-- not the message rowid exposed in old, navigation-only toasts.
CREATE TABLE mail_notification_action (
  token TEXT PRIMARY KEY CHECK(length(token)=32),
  message_id INTEGER NOT NULL UNIQUE REFERENCES message(id) ON DELETE CASCADE,
  expires INTEGER NOT NULL,
  used INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX mail_notification_action_expires ON mail_notification_action(expires);
"#;

const V38: &str = r#"
-- Mail filters (backlogv2 S7.1) and what a From address carries (S7.2).
CREATE TABLE mail_filter (
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  position INTEGER NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  from_text TEXT NOT NULL DEFAULT '',
  to_text TEXT NOT NULL DEFAULT '',
  subject_text TEXT NOT NULL DEFAULT '',
  list_text TEXT NOT NULL DEFAULT '',
  has_attachment INTEGER NOT NULL DEFAULT 0,
  place TEXT NOT NULL CHECK(place IN ('stay','folder','archive','trash')),
  folder_id INTEGER REFERENCES mailbox(id) ON DELETE SET NULL,
  mark_read INTEGER NOT NULL DEFAULT 0,
  flag INTEGER NOT NULL DEFAULT 0,
  quiet INTEGER NOT NULL DEFAULT 0,
  gmail_filter TEXT,
  created_at INTEGER NOT NULL
);
CREATE INDEX mail_filter_order ON mail_filter(account_id,position);
-- Messages a filter has handled, so one put back in the Inbox is left there.
CREATE TABLE mail_filter_handled (
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  message_key TEXT NOT NULL,
  at INTEGER NOT NULL,
  PRIMARY KEY (account_id,message_key)
) WITHOUT ROWID;
-- The last mail_notification_arrival the account's filters have seen.
ALTER TABLE account ADD COLUMN filters_through INTEGER NOT NULL DEFAULT 0;
ALTER TABLE identity ADD COLUMN reply_to TEXT;
"#;

/// v40 (backlogv2 S7.3): a filter can tag, and the flags of stored IMAP mail are read once more,
/// because keywords were not kept before.
const V40: &str = r#"
ALTER TABLE mail_filter ADD COLUMN tag_id INTEGER REFERENCES mailbox(id) ON DELETE SET NULL;
UPDATE sync_state SET highest_modseq = NULL WHERE kind = 'imap';
"#;

/// v43 (plan.md E8.1): which conversation each Message-ID belongs to, its own and the ones it
/// names, so mail joins its conversation whatever order it arrives in.
const V43: &str = r#"
CREATE TABLE thread_reference (
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  message_key TEXT NOT NULL,
  thread_id INTEGER NOT NULL REFERENCES thread(id) ON DELETE CASCADE,
  PRIMARY KEY (account_id, message_key)
) WITHOUT ROWID;
CREATE INDEX thread_reference_thread ON thread_reference(thread_id);
"#;

/// v42 (backlogv2 S7.7, S7.8, S7.10): searches kept in the sidebar, message templates, what
/// Snail put on a server as its filters, and which read receipt requests have been answered. The answer is kept by Message-ID, because IMAP can bring
/// the same message back as a new row.
const V42: &str = r#"
CREATE TABLE saved_search (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  query TEXT NOT NULL UNIQUE
);
CREATE TABLE template (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  subject TEXT NOT NULL,
  body TEXT NOT NULL,
  rich INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE read_receipt (
  message_key TEXT PRIMARY KEY,
  sent INTEGER NOT NULL,
  answered_at INTEGER NOT NULL
);
ALTER TABLE account ADD COLUMN sieve_state TEXT;
"#;

/// v41 (backlogv2 S8.2): a note on a contact, for the address book kept on this computer. iCloud
/// books synced before this have none, so they are read again.
const V41: &str = r#"
ALTER TABLE provider_contact ADD COLUMN note TEXT;
UPDATE provider_contact_sync SET cursor = NULL
 WHERE account_id IN (SELECT id FROM account WHERE kind = 'icloud');
"#;

/// v39 (backlog-rss R10): one feed service, what each feed and item is called there, and the
/// changes still to send to it.
const V39: &str = r#"
CREATE TABLE feed_service (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  kind TEXT NOT NULL,
  base_url TEXT NOT NULL,
  username TEXT NOT NULL,
  -- Where the next sync carries on from, in the service's own terms.
  cursor TEXT,
  connected_at INTEGER NOT NULL,
  last_sync_at INTEGER,
  next_sync_at INTEGER NOT NULL DEFAULT 0,
  error TEXT
);
-- A feed with a `remote_id` is read from the service, never from its own site. `remote_title` and
-- `remote_folder` are what the service last said ('' for no folder), so only a change made there
-- replaces what the user set here.
ALTER TABLE feed ADD COLUMN remote_id TEXT;
ALTER TABLE feed ADD COLUMN remote_title TEXT;
ALTER TABLE feed ADD COLUMN remote_folder TEXT;
CREATE UNIQUE INDEX feed_by_remote ON feed (remote_id) WHERE remote_id IS NOT NULL;
ALTER TABLE feed_item ADD COLUMN remote_id TEXT;
CREATE INDEX feed_item_by_remote ON feed_item (remote_id) WHERE remote_id IS NOT NULL;
-- Changes to send. `target` is the service's id for an item or an unsubscribed feed, and Snail's
-- own feed id for 'subscribe' and 'edit'. A newer change replaces the older under a new id.
CREATE TABLE feed_service_op (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL CHECK (kind IN ('read','star','subscribe','edit','unsubscribe')),
  target TEXT NOT NULL,
  value INTEGER NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  UNIQUE (kind, target)
);
-- Articles the service lists but Snail has nowhere to put, so they are not asked for again.
CREATE TABLE feed_service_skip (remote_id TEXT PRIMARY KEY) WITHOUT ROWID;
"#;

const V33: &str = r#"
CREATE TABLE blocked_sender(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    address TEXT NOT NULL COLLATE NOCASE,
    local_enabled INTEGER NOT NULL DEFAULT 1,
    gmail_filter TEXT,
    PRIMARY KEY(account_id,address)
);
CREATE TABLE muted_thread(
    thread_id INTEGER PRIMARY KEY REFERENCES thread(id) ON DELETE CASCADE
);
ALTER TABLE message ADD COLUMN local_blocked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE message ADD COLUMN local_read_override INTEGER NOT NULL DEFAULT 0;
ALTER TABLE message ADD COLUMN snoozed_until INTEGER;
ALTER TABLE message ADD COLUMN inbox_returned_at INTEGER;
CREATE INDEX message_snoozed ON message(snoozed_until,id) WHERE snoozed_until IS NOT NULL;
CREATE INDEX message_blocked ON message(date DESC,id DESC) WHERE local_blocked=1;
CREATE INDEX message_hygiene_sender ON message(account_id,from_addr COLLATE NOCASE);
CREATE INDEX message_inbox_order ON message(mailbox_id,COALESCE(inbox_returned_at,date) DESC,id DESC)
    WHERE snoozed_until IS NULL AND local_blocked=0;
CREATE INDEX message_reply_parent ON message(account_id,in_reply_to) WHERE in_reply_to IS NOT NULL;
CREATE TABLE followup_dismissal(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    message_key TEXT NOT NULL,
    PRIMARY KEY(account_id,message_key)
);
CREATE TRIGGER message_inbox_hygiene_new AFTER INSERT ON message
WHEN (SELECT kind FROM mailbox WHERE id=NEW.mailbox_id) NOT IN ('sent','drafts','trash')
BEGIN
    UPDATE message SET local_blocked=1
    WHERE id=NEW.id AND EXISTS(SELECT 1 FROM blocked_sender
        WHERE account_id=NEW.account_id AND address=NEW.from_addr AND local_enabled=1);
    UPDATE message SET unread=0,local_read_override=-1
    WHERE id=NEW.id AND EXISTS(SELECT 1 FROM muted_thread WHERE thread_id=NEW.thread_id);
END;
CREATE TRIGGER message_inbox_hygiene_move AFTER UPDATE OF mailbox_id ON message
WHEN NEW.mailbox_id IS NOT OLD.mailbox_id
BEGIN
    UPDATE message SET local_blocked=COALESCE(
      (SELECT 1 FROM blocked_sender WHERE account_id=NEW.account_id AND address=NEW.from_addr AND local_enabled=1
        AND (SELECT kind FROM mailbox WHERE id=NEW.mailbox_id) NOT IN ('sent','drafts','trash')),0),
      snoozed_until=CASE WHEN (SELECT kind FROM mailbox WHERE id=NEW.mailbox_id)='inbox' THEN NEW.snoozed_until END,
      inbox_returned_at=CASE WHEN (SELECT kind FROM mailbox WHERE id=NEW.mailbox_id)='inbox' THEN NEW.inbox_returned_at END
    WHERE id=NEW.id;
END;
"#;

const V32: &str = r#"
ALTER TABLE pending_op ADD COLUMN not_before INTEGER;
CREATE INDEX pending_send_due ON pending_op(not_before, account_id, created_at)
 WHERE operation = 'send' AND state IN ('pending', 'failed');
CREATE TABLE draft_replica (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    message_id INTEGER UNIQUE REFERENCES message(id) ON DELETE SET NULL,
    remote_id TEXT,
    remote_version TEXT,
    synced_hash TEXT,
    private INTEGER NOT NULL DEFAULT 0,
    changed_at INTEGER NOT NULL,
    UNIQUE(account_id,remote_id)
);
CREATE INDEX draft_replica_account ON draft_replica(account_id);
CREATE TABLE draft_sync_attempt (
    account_id INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    attempted_at INTEGER NOT NULL
);
INSERT INTO draft_replica(account_id,message_id,changed_at)
 SELECT m.account_id,m.id,COALESCE(m.date,0) FROM message m
 JOIN mailbox b ON b.id=m.mailbox_id WHERE b.kind='drafts' AND m.provider='local';
"#;

const V31: &str = r#"
ALTER TABLE mailbox ADD COLUMN provider_key TEXT;
ALTER TABLE message ADD COLUMN raw_size INTEGER;
CREATE INDEX message_flagged ON message(starred, date DESC) WHERE starred = 1;
CREATE INDEX message_raw_size_source ON message(raw_hash) WHERE raw_size IS NULL AND raw_hash IS NOT NULL;
CREATE UNIQUE INDEX mailbox_remote_key ON mailbox(account_id, provider_key) WHERE provider_key IS NOT NULL;
INSERT OR IGNORE INTO mailbox(account_id, name, kind)
    SELECT id, 'Junk', 'junk' FROM account WHERE kind = 'gmail';
UPDATE message AS m
   SET mailbox_id = (SELECT b.id FROM mailbox b WHERE b.account_id = m.account_id AND b.kind = 'junk' LIMIT 1)
 WHERE m.provider = 'gmail' AND m.account_id IN (SELECT id FROM account WHERE kind = 'gmail')
   AND EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(m.labels_json) THEN m.labels_json ELSE '[]' END) WHERE value = 'SPAM')
   AND NOT EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(m.labels_json) THEN m.labels_json ELSE '[]' END) WHERE value = 'TRASH')
   AND EXISTS (SELECT 1 FROM mailbox b WHERE b.account_id = m.account_id AND b.kind = 'junk');
UPDATE mailbox AS b
   SET unread = (SELECT count(*) FROM message WHERE mailbox_id = b.id AND unread = 1),
       total = (SELECT count(*) FROM message WHERE mailbox_id = b.id)
 WHERE b.account_id IN (SELECT id FROM account WHERE kind = 'gmail');
"#;

const V30: &str = r#"
CREATE TABLE mail_account_settings (
    account_id INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    settings TEXT NOT NULL
);
CREATE TABLE account_connection (
    account_id INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    last_success INTEGER,
    last_error TEXT,
    needs_sign_in INTEGER NOT NULL DEFAULT 0
);
"#;

const V29: &str = r#"
ALTER TABLE reminder_delivery ADD COLUMN snoozed_until INTEGER;
DROP INDEX reminder_delivery_due;
CREATE INDEX reminder_delivery_due
ON reminder_delivery (fired_at, COALESCE(snoozed_until, due_utc));
ALTER TABLE day_plan ADD COLUMN summarized INTEGER NOT NULL DEFAULT 0;
"#;

/// Apply migrations up to `target` (default: latest). Returns the resulting version.
pub fn migrate(conn: &mut Connection, target: Option<u32>) -> Result<u32> {
    let target = target.unwrap_or_else(latest_version).min(latest_version());
    let mut current = version(conn)?;
    while current < target {
        let (name, sql) = MIGRATIONS[current as usize];
        let rebuild = FOREIGN_KEYS_OFF.contains(&name);
        let enforced: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        if rebuild {
            conn.pragma_update(None, "foreign_keys", "OFF")?;
        }
        let result = (|| -> Result<()> {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("migration {name}"))?;
            if rebuild {
                // Every reference must still resolve before the rebuild is allowed to commit.
                let dangling: i64 =
                    tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                        row.get(0)
                    })?;
                anyhow::ensure!(
                    dangling == 0,
                    "migration {name} left {dangling} dangling references"
                );
            }
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [format!("{}", current + 1)],
            )?;
            tx.commit()?;
            Ok(())
        })();
        if rebuild && enforced != 0 {
            conn.pragma_update(None, "foreign_keys", "ON")?;
        }
        result?;
        current += 1;
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Connection {
        Connection::open_in_memory().expect("in-memory sqlite")
    }

    #[test]
    fn d3_upgrade_refiles_cached_gmail_spam_without_moving_trash() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        migrate(&mut conn, Some(30)).unwrap();
        conn.execute("INSERT INTO account(id, kind, address, created_at) VALUES (1,'gmail','test@example.test',0)", []).unwrap();
        conn.execute(
            "INSERT INTO mailbox(id, account_id, name, kind) VALUES (10,1,'Archive','archive')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO message(id,account_id,mailbox_id,provider,labels_json,unread) VALUES (1,1,10,'gmail','[\"SPAM\"]',1),(2,1,10,'gmail','[\"SPAM\",\"TRASH\"]',0)", []).unwrap();
        migrate(&mut conn, None).unwrap();
        let folder =
            |id| {
                conn.query_row(
            "SELECT b.kind FROM message m JOIN mailbox b ON b.id=m.mailbox_id WHERE m.id=?1",
            [id], |row| row.get::<_,String>(0),
        ).unwrap()
            };
        assert_eq!(folder(1), "junk");
        assert_eq!(folder(2), "archive");
    }

    #[test]
    fn a_fresh_store_reaches_latest() {
        let mut conn = memory();
        assert_eq!(version(&conn).unwrap(), 0);
        let v = migrate(&mut conn, None).unwrap();
        assert_eq!(v, latest_version());
        assert_eq!(version(&conn).unwrap(), v);
    }

    #[test]
    fn migrate_is_idempotent() {
        let mut conn = memory();
        migrate(&mut conn, None).unwrap();
        migrate(&mut conn, None).unwrap();
        assert_eq!(version(&conn).unwrap(), latest_version());
    }

    #[test]
    fn v1_to_v2_preserves_rows_and_adds_the_index() {
        let mut conn = memory();
        migrate(&mut conn, Some(1)).unwrap();
        assert_eq!(version(&conn).unwrap(), 1);

        conn.execute(
            "INSERT INTO account (kind, address, created_at) VALUES ('gmail', 'a@b.c', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (account_id, provider, subject, from_addr, to_json)
             VALUES (1, 'gmail', 'Quarterly numbers', 'boss@example.com', 'me@example.com')",
            [],
        )
        .unwrap();

        // Walking v1→v2 adds the sender index without touching the existing row.
        migrate(&mut conn, Some(2)).unwrap();
        assert_eq!(version(&conn).unwrap(), 2);
        let index: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'message_by_from'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1);
        let messages: i64 = conn
            .query_row("SELECT count(*) FROM message", [], |r| r.get(0))
            .unwrap();
        assert_eq!(messages, 1, "the v1 row survives the migration");
    }

    #[test]
    fn foreign_keys_cascade() {
        let mut conn = memory();
        migrate(&mut conn, None).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'gmail', 'a@b.c', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, account_id, provider, subject) VALUES (1, 1, 'gmail', 'x')",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM account WHERE id = 1", [])
            .unwrap();
        let left: i64 = conn
            .query_row("SELECT count(*) FROM message", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "deleting an account removes its messages");
    }

    #[test]
    fn the_search_index_tracks_inserts_and_cascades() {
        let mut conn = memory();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        migrate(&mut conn, None).unwrap();
        conn.execute(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'gmail', 'a@b.c', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, account_id, provider, subject, body_text)
             VALUES (1, 1, 'gmail', 'Quarterly numbers', 'the almanac geometry checks out')",
            [],
        )
        .unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_fts WHERE message_fts MATCH 'almanac'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1, "the insert trigger indexed the body");

        // The interesting case: the FTS delete trigger must survive a foreign-key cascade, when the
        // message row is already gone and cannot be read back from the content table.
        conn.execute("DELETE FROM account WHERE id = 1", [])
            .unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_fts WHERE message_fts MATCH 'almanac'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 0, "the cascade removed the index row too");
    }

    #[test]
    fn migrating_an_existing_store_backfills_the_index() {
        let mut conn = memory();
        migrate(&mut conn, Some(3)).unwrap();
        conn.execute(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'gmail', 'a@b.c', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, account_id, provider, subject) VALUES (1, 1, 'gmail', 'legacy subject')",
            [],
        )
        .unwrap();

        migrate(&mut conn, Some(4)).unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_fts WHERE message_fts MATCH 'legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            hits, 1,
            "the rebuild indexed a row that predates the migration"
        );
    }

    #[test]
    fn mailbox_sync_selection_defaults_on_for_existing_rows() {
        let mut conn = memory();
        migrate(&mut conn, Some(8)).unwrap();
        conn.execute(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'gmail', 'a@b.c', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mailbox (id, account_id, name, kind) VALUES (1, 1, 'Inbox', 'inbox')",
            [],
        )
        .unwrap();

        migrate(&mut conn, Some(9)).unwrap();
        let enabled: i64 = conn
            .query_row("SELECT sync_enabled FROM mailbox WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(enabled, 1);
    }
    #[test]
    fn v10_keys_imap_rows_by_mailbox_and_keeps_everything_else() {
        let mut conn = memory();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        migrate(&mut conn, Some(9)).unwrap();
        conn.execute_batch(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'icloud', 'a@me.com', 0);
             INSERT INTO mailbox (id, account_id, name) VALUES (1, 1, 'INBOX'), (2, 1, 'Archive');
             INSERT INTO message (id, account_id, mailbox_id, provider, imap_uid, imap_uidvalidity,
                                  subject, body_text)
                 VALUES (7, 1, 1, 'imap', 42, 1000, 'Quarterly numbers', 'the forecast');
             INSERT INTO attachment (message_id, filename) VALUES (7, 'q3.pdf');",
        )
        .unwrap();

        migrate(&mut conn, Some(10)).unwrap();

        let attachments: i64 = conn
            .query_row(
                "SELECT count(*) FROM attachment WHERE message_id = 7",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            attachments, 1,
            "the rebuild must not cascade into child rows"
        );
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1, "enforcement is restored afterwards");
        let hit: i64 = conn
            .query_row(
                "SELECT rowid FROM message_fts WHERE message_fts MATCH 'forecast'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hit, 7, "search still finds the row under its old id");

        // The same UIDVALIDITY and UID in another mailbox is a different message now...
        conn.execute(
            "INSERT INTO message (account_id, mailbox_id, provider, imap_uid, imap_uidvalidity)
             VALUES (1, 2, 'imap', 42, 1000)",
            [],
        )
        .unwrap();
        // ...but within one mailbox it is still the same one.
        assert!(
            conn.execute(
                "INSERT INTO message (account_id, mailbox_id, provider, imap_uid, imap_uidvalidity)
                 VALUES (1, 1, 'imap', 42, 1000)",
                [],
            )
            .is_err()
        );
        // The triggers came back with the table.
        conn.execute("DELETE FROM message WHERE id = 7", [])
            .unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_fts WHERE message_fts MATCH 'forecast'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn every_task_moves_into_reminders() {
        use chrono::{Local, TimeZone};
        let mut conn = memory();
        migrate(&mut conn, Some(18)).unwrap();
        conn.execute(
            "INSERT INTO account (id, kind, address, created_at) VALUES (1, 'gmail', 'a@b.c', 0)",
            [],
        )
        .unwrap();
        // Local midnight (date-only), 15:30 local (timed), and a done one with no date.
        let midnight = Local
            .with_ymd_and_hms(2026, 12, 4, 0, 0, 0)
            .earliest()
            .unwrap()
            .timestamp();
        let afternoon = midnight + 15 * 3600 + 30 * 60;
        for (id, title, due, done) in [
            (7, "Renew passport", Some(midnight), 0),
            (8, "Call at half three", Some(afternoon), 0),
            (9, "Done already", None, 1),
        ] {
            conn.execute(
                "INSERT INTO task (id, account_id, title, due_utc, done, created_at)
                 VALUES (?1, 1, ?2, ?3, ?4, 50)",
                rusqlite::params![id, title, due, done],
            )
            .unwrap();
        }
        migrate(&mut conn, None).unwrap();
        let rows: Vec<(i64, String, Option<String>, Option<i64>, Option<i64>)> = conn
            .prepare(
                "SELECT id, title, due_date, due_minute, completed_at FROM reminder_item ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    7,
                    "Renew passport".into(),
                    Some("2026-12-04".into()),
                    None,
                    None
                ),
                (
                    8,
                    "Call at half three".into(),
                    Some("2026-12-04".into()),
                    Some(15 * 60 + 30),
                    None
                ),
                (9, "Done already".into(), None, None, Some(50)),
            ]
        );
        let task_table: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'task'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(task_table, 0);
    }
}
