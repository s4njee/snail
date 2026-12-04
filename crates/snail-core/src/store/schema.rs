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
}
