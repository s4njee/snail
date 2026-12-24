//! Calendars that need no account (backlog-calendar C1): local calendars, subscribed ICS
//! calendars, and the edits the user makes to any calendar's name and colour.
//!
//! Local and subscribed calendars hang off one `kind = 'local'` account, the same kind `.eml`
//! imports use, so the rest of the store (events, alerts, cascades) treats them like any other
//! calendar. Sync and Settings already skip local accounts.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::{CalendarRow, EventRow, Store, upsert_calendar_event};
use crate::calendar::CalendarEvent;

/// The local account that holds local and subscribed calendars.
pub const LOCAL_CALENDAR_ADDRESS: &str = "calendar@local";
/// What the sidebar calls that account.
const LOCAL_CALENDAR_NAME: &str = "On this computer";
/// Provider names on `calendar.provider`.
pub const LOCAL_PROVIDER: &str = "local";
pub const SUBSCRIPTION_PROVIDER: &str = "subscription";
/// How often a subscription refreshes when its feed does not say (C1.5).
const DEFAULT_REFRESH_SECS: i64 = 24 * 60 * 60;
/// The fastest a feed may ask to be refreshed.
const MIN_REFRESH_SECS: i64 = 60 * 60;

/// A calendar subscribed by address (C1.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarSubscription {
    pub calendar_id: i64,
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_at: Option<i64>,
    pub next_fetch_at: i64,
    pub refresh_secs: Option<i64>,
    pub error: Option<String>,
}

fn subscription_row(row: &rusqlite::Row) -> rusqlite::Result<CalendarSubscription> {
    Ok(CalendarSubscription {
        calendar_id: row.get(0)?,
        url: row.get(1)?,
        etag: row.get(2)?,
        last_modified: row.get(3)?,
        fetched_at: row.get(4)?,
        next_fetch_at: row.get(5)?,
        refresh_secs: row.get(6)?,
        error: row.get(7)?,
    })
}

const SUBSCRIPTION_COLUMNS: &str =
    "calendar_id, url, etag, last_modified, fetched_at, next_fetch_at, refresh_secs, error";

impl Store {
    /// The local account for calendars, made the first time it is needed.
    pub fn local_calendar_account(&self, now: i64) -> Result<i64> {
        if let Some(account) = self.account_by_address("local", LOCAL_CALENDAR_ADDRESS)? {
            return Ok(account.id);
        }
        self.insert_account(
            "local",
            LOCAL_CALENDAR_ADDRESS,
            Some(LOCAL_CALENDAR_NAME),
            now,
        )
    }

    /// Every calendar, from every account, local ones included, in a stable order: accounts as
    /// added, then calendars as found.
    pub fn all_calendars(&self) -> Result<Vec<CalendarRow>> {
        let mut rows = Vec::new();
        for account in self.accounts()? {
            rows.extend(self.calendars_for_account(account.id)?);
        }
        Ok(rows)
    }

    /// Whether any account syncs with a provider. Without one, Calendar runs on its own.
    pub fn has_remote_accounts(&self) -> Result<bool> {
        Ok(self
            .accounts()?
            .iter()
            .any(|account| account.kind != "local"))
    }

    /// A new calendar on this computer (C1.1). Returns its id.
    pub fn create_local_calendar(&self, name: &str, swatch: Option<u8>, now: i64) -> Result<i64> {
        let account = self.local_calendar_account(now)?;
        self.with_db(|conn| {
            conn.execute(
                "INSERT INTO calendar (account_id, provider, remote_id, name, selected, read_only,
                     subscribed, swatch)
                 VALUES (?1, ?2, ?3, ?4, 1, 0, 1, ?5)",
                params![
                    account,
                    LOCAL_PROVIDER,
                    format!("local-{now}-{}", unique_suffix()),
                    name.trim(),
                    swatch.map(i64::from),
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Rename a calendar. A local or subscribed calendar takes the name itself; a provider's keeps
    /// its own and shows this one on this computer only.
    pub fn rename_calendar(&self, calendar_id: i64, name: &str) -> Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "A calendar needs a name.");
        self.with_db(|conn| {
            conn.execute(
                "UPDATE calendar SET
                    name = CASE WHEN provider IN (?2, ?3) THEN ?4 ELSE name END,
                    display_name = CASE WHEN provider IN (?2, ?3) THEN NULL ELSE ?4 END
                 WHERE id = ?1",
                params![calendar_id, LOCAL_PROVIDER, SUBSCRIPTION_PROVIDER, name],
            )?;
            Ok(())
        })
    }

    /// Record a name and colour the provider has accepted, in place of any kept only here.
    pub fn set_provider_calendar(
        &self,
        calendar_id: i64,
        name: Option<&str>,
        colour: Option<&str>,
    ) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE calendar SET
                    name = COALESCE(?2, name),
                    display_name = CASE WHEN ?2 IS NULL THEN display_name END,
                    color = COALESCE(?3, color),
                    swatch = CASE WHEN ?3 IS NULL THEN swatch END
                 WHERE id = ?1",
                params![calendar_id, name, colour],
            )?;
            Ok(())
        })
    }

    /// Every stored event with this UID that has not been deleted: the same meeting can be in
    /// several calendars, and a series can have rows for its changed occurrences.
    pub fn events_by_ical_uid(&self, uid: &str) -> Result<Vec<super::EventRow>> {
        let ids: Vec<i64> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id FROM event WHERE ical_uid = ?1
                 AND COALESCE(lower(status), '') != 'cancelled' ORDER BY id",
            )?;
            let rows = statement.query_map([uid], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        let mut rows = Vec::new();
        for id in ids {
            rows.extend(self.event_by_id(id)?);
        }
        Ok(rows)
    }

    /// What a queued operation would send now.
    pub fn op_payload(&self, operation: i64) -> Result<Option<String>> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT payload_json FROM pending_op WHERE id = ?1",
                [operation],
                |row| row.get(0),
            )?)
        })
    }

    /// The provider took a write. Later writes for the same event were made against the version
    /// before it, so they get its address and version, or an event edited twice before a sync
    /// would conflict with itself or be created twice.
    pub fn settle_calendar_write(
        &self,
        operation: i64,
        event_id: i64,
        sent: &crate::calendar::CalendarWrite,
        accepted: &CalendarEvent,
    ) -> Result<()> {
        use crate::calendar::CalendarWrite;
        let CalendarWrite::Put {
            event: sent,
            base_etag: sent_base,
            ..
        } = sent
        else {
            return Ok(());
        };
        let later = self.transaction(|tx| {
            let mut statement = tx.prepare(
                "SELECT id, target_id, payload_json FROM pending_op
                 WHERE id > ?1 AND target_kind = 'event' AND state IN ('pending', 'failed')
                   AND operation IN ('calendar_put', 'calendar_delete')",
            )?;
            let waiting: Vec<(i64, Option<i64>, String)> = statement
                .query_map([operation], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut later = false;
            for (id, target, payload) in waiting {
                let mut write: CalendarWrite = serde_json::from_str(&payload)?;
                let (event, base) = match &mut write {
                    CalendarWrite::Put {
                        event, base_etag, ..
                    }
                    | CalendarWrite::Delete {
                        event, base_etag, ..
                    } => (event, base_etag),
                };
                if target == Some(event_id) {
                    later = true;
                    if *base != *sent_base {
                        continue;
                    }
                    event.remote_id.clone_from(&accepted.remote_id);
                    event.href.clone_from(&accepted.href);
                    event.etag.clone_from(&accepted.etag);
                    base.clone_from(&accepted.etag);
                } else if event.recurring_event_id.as_ref() == Some(&sent.remote_id)
                    && sent.remote_id != accepted.remote_id
                {
                    event.recurring_event_id = Some(accepted.remote_id.clone());
                } else {
                    continue;
                }
                tx.execute(
                    "UPDATE pending_op SET payload_json = ?2 WHERE id = ?1",
                    params![id, serde_json::to_string(&write)?],
                )?;
            }
            if sent.remote_id != accepted.remote_id {
                tx.execute(
                    "UPDATE event SET recurring_event_id = ?3 WHERE recurring_event_id = ?2
                       AND calendar_id = (SELECT calendar_id FROM event WHERE id = ?1)",
                    params![event_id, sent.remote_id, accepted.remote_id],
                )?;
            }
            if later {
                // The row already shows the later edit.
                tx.execute(
                    "UPDATE event SET remote_id = ?2, href = ?3, etag = ?4, server_ical = ?5
                     WHERE id = ?1",
                    params![
                        event_id,
                        accepted.remote_id,
                        accepted.href,
                        accepted.etag,
                        accepted.raw_ical
                    ],
                )?;
            }
            Ok(later)
        })?;
        if later {
            Ok(())
        } else {
            self.accept_calendar_write(event_id, accepted)
        }
    }

    /// Pick one of the theme's calendar colours, or `None` for the one chosen by id.
    pub fn set_calendar_swatch(&self, calendar_id: i64, swatch: Option<u8>) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE calendar SET swatch = ?2 WHERE id = ?1",
                params![calendar_id, swatch.map(i64::from)],
            )?;
            Ok(())
        })
    }

    /// Delete a local or subscribed calendar and everything in it. Provider calendars are not
    /// deleted here: their events belong to the provider.
    pub fn delete_local_calendar(&self, calendar_id: i64) -> Result<()> {
        self.with_db(|conn| {
            let deleted = conn.execute(
                "DELETE FROM calendar WHERE id = ?1 AND provider IN (?2, ?3)",
                params![calendar_id, LOCAL_PROVIDER, SUBSCRIPTION_PROVIDER],
            )?;
            anyhow::ensure!(
                deleted == 1,
                "Only calendars on this computer can be deleted."
            );
            Ok(())
        })
    }

    /// Write an event straight into a local calendar: there is no provider to queue it for.
    pub fn put_local_event(&self, calendar_id: i64, event: &CalendarEvent) -> Result<i64> {
        self.transaction(|tx| {
            let id = upsert_calendar_event(tx, calendar_id, event, false)?;
            tx.execute(
                "UPDATE event SET raw_ical = ?2, server_ical = NULL, conflict_json = NULL
                 WHERE id = ?1",
                params![id, event.raw_ical],
            )?;
            Ok(id)
        })
    }

    /// Persist all pieces of a Timeline edit together. In particular, we must not shorten a
    /// series without also writing (or enqueueing) its successor.
    pub fn put_calendar_motion(
        &self,
        calendar: &super::CalendarRow,
        mutation: &crate::calendar::ScopedEventMutation,
        color: Option<&str>,
        now: i64,
    ) -> Result<Vec<i64>> {
        use crate::calendar::CalendarWrite;
        self.transaction(|tx| {
            let writable: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM calendar WHERE id = ?1 AND read_only = 0 AND subscribed = 1)",
                [calendar.id], |row| row.get(0),
            )?;
            anyhow::ensure!(writable, "That calendar is read-only or no longer available.");
            let mut ids = Vec::new();
            for (kind, event) in [("master", &mutation.master), ("exception", &mutation.exception), ("successor", &mutation.successor)] {
                let Some(event) = event else { continue; };
                let id = upsert_calendar_event(tx, calendar.id, event, false)?;
                if let Some(color) = color {
                    tx.execute("UPDATE event SET color = ?2 WHERE id = ?1", params![id, color])?;
                }
                if calendar.provider != LOCAL_PROVIDER {
                    let write = CalendarWrite::Put { calendar: calendar.info.clone(), event: event.clone(), base_etag: event.etag.clone() };
                    tx.execute(
                        "INSERT INTO pending_op (account_id, target_kind, target_id, operation, payload_json,
                         idempotency_key, attempts, state, created_at, updated_at)
                         VALUES (?1, 'event', ?2, 'calendar_put', ?3, ?4, 0, 'pending', ?5, ?5)",
                        params![calendar.account_id, id, serde_json::to_string(&write)?,
                            format!("event:{}:{kind}:{}", event.remote_id, event.sequence.unwrap_or(0)), now],
                    )?;
                }
                ids.push(id);
            }
            Ok(ids)
        })
    }

    /// Delete an event from a local calendar, with the moved or edited occurrences of its series.
    pub fn delete_local_event(&self, event_id: i64) -> Result<()> {
        self.transaction(|tx| {
            let found: Option<(i64, String)> = tx
                .query_row(
                    "SELECT calendar_id, remote_id FROM event WHERE id = ?1",
                    [event_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((calendar_id, remote_id)) = found {
                tx.execute(
                    "DELETE FROM event WHERE calendar_id = ?1 AND recurring_event_id = ?2",
                    params![calendar_id, remote_id],
                )?;
            }
            tx.execute("DELETE FROM event WHERE id = ?1", [event_id])?;
            Ok(())
        })
    }

    /// The moved or edited occurrences of a series, for moving or copying it whole (C1.7).
    pub fn event_exceptions(&self, calendar_id: i64, series: &str) -> Result<Vec<EventRow>> {
        let ids: Vec<i64> = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id FROM event WHERE calendar_id = ?1 AND recurring_event_id = ?2",
            )?;
            let ids = statement
                .query_map(params![calendar_id, series], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        })?;
        let mut rows = Vec::new();
        for id in ids {
            rows.extend(self.event_by_id(id)?);
        }
        Ok(rows)
    }

    /// Every event in a calendar, masters and exceptions, for export (C1.4).
    pub fn events_in_calendar(&self, calendar_id: i64) -> Result<Vec<EventRow>> {
        let ids: Vec<i64> = self.with_db(|conn| {
            let mut statement =
                conn.prepare("SELECT id FROM event WHERE calendar_id = ?1 ORDER BY start_utc, id")?;
            let ids = statement
                .query_map([calendar_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        })?;
        let mut rows = Vec::new();
        for id in ids {
            rows.extend(self.event_by_id(id)?);
        }
        Ok(rows)
    }

    /// The UIDs already in a calendar, to skip duplicates on import (C1.4).
    pub fn calendar_uids(&self, calendar_id: i64) -> Result<std::collections::HashSet<String>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT ical_uid FROM event WHERE calendar_id = ?1 AND ical_uid IS NOT NULL
                   AND recurring_event_id IS NULL",
            )?;
            let uids = statement
                .query_map([calendar_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(uids)
        })
    }

    // ----- subscriptions (C1.5) ----------------------------------------------------------------

    /// Subscribe to an ICS address as a read-only calendar. Subscribing twice to one address
    /// returns the calendar already there.
    pub fn create_calendar_subscription(&self, url: &str, name: &str, now: i64) -> Result<i64> {
        if let Some(existing) = self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT calendar_id FROM calendar_subscription WHERE url = ?1",
                    [url],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?)
        })? {
            return Ok(existing);
        }
        let account = self.local_calendar_account(now)?;
        self.transaction(|tx| {
            tx.execute(
                "INSERT INTO calendar (account_id, provider, remote_id, name, selected, read_only,
                     subscribed)
                 VALUES (?1, ?2, ?3, ?4, 1, 1, 1)",
                params![account, SUBSCRIPTION_PROVIDER, url, name.trim()],
            )?;
            let calendar_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO calendar_subscription (calendar_id, url, next_fetch_at)
                 VALUES (?1, ?2, 0)",
                params![calendar_id, url],
            )?;
            Ok(calendar_id)
        })
    }

    pub fn calendar_subscription(&self, calendar_id: i64) -> Result<Option<CalendarSubscription>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SUBSCRIPTION_COLUMNS} FROM calendar_subscription
                         WHERE calendar_id = ?1"
                    ),
                    [calendar_id],
                    subscription_row,
                )
                .optional()?)
        })
    }

    /// Subscriptions whose refresh is due, or all of them with `force`.
    pub fn due_calendar_subscriptions(
        &self,
        now: i64,
        force: bool,
    ) -> Result<Vec<CalendarSubscription>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {SUBSCRIPTION_COLUMNS} FROM calendar_subscription
                 WHERE ?2 OR next_fetch_at <= ?1 ORDER BY next_fetch_at"
            ))?;
            let rows = statement
                .query_map(params![now, force], subscription_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The feed did not change (304) or could not be read: note when, and when to try again.
    pub fn record_subscription_check(
        &self,
        calendar_id: i64,
        error: Option<&str>,
        retry_after: Option<i64>,
        now: i64,
    ) -> Result<()> {
        self.with_db(|conn| {
            let refresh: Option<i64> = conn
                .query_row(
                    "SELECT refresh_secs FROM calendar_subscription WHERE calendar_id = ?1",
                    [calendar_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let wait = match (error, retry_after) {
                (_, Some(retry)) => retry.max(MIN_REFRESH_SECS),
                // A failing feed is tried again in a few hours, not every pass.
                (Some(_), None) => 6 * 60 * 60,
                (None, None) => refresh.unwrap_or(DEFAULT_REFRESH_SECS),
            };
            conn.execute(
                "UPDATE calendar_subscription SET fetched_at = ?2, next_fetch_at = ?3, error = ?4
                 WHERE calendar_id = ?1",
                params![calendar_id, now, now + wait, error],
            )?;
            Ok(())
        })
    }

    /// The feed changed: replace the calendar's events with these, keeping rows whose UID is
    /// still there (so open editors and alerts stay attached), and record the validators.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_subscription_events(
        &self,
        calendar_id: i64,
        events: &[CalendarEvent],
        name: Option<&str>,
        etag: Option<&str>,
        last_modified: Option<&str>,
        refresh_secs: Option<i64>,
        now: i64,
    ) -> Result<()> {
        let refresh = refresh_secs.map(|secs| secs.max(MIN_REFRESH_SECS));
        self.transaction(|tx| {
            let mut kept = Vec::with_capacity(events.len());
            for event in events {
                kept.push(upsert_calendar_event(tx, calendar_id, event, true)?);
            }
            let existing: Vec<i64> = {
                let mut statement = tx.prepare("SELECT id FROM event WHERE calendar_id = ?1")?;
                statement
                    .query_map([calendar_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let kept: std::collections::HashSet<i64> = kept.into_iter().collect();
            for id in existing.into_iter().filter(|id| !kept.contains(id)) {
                tx.execute("DELETE FROM event WHERE id = ?1", [id])?;
            }
            if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
                // The feed's own name, until the user renames it.
                tx.execute(
                    "UPDATE calendar SET name = ?2 WHERE id = ?1 AND (name IS NULL OR name = '')",
                    params![calendar_id, name],
                )?;
            }
            let wait = refresh.unwrap_or(DEFAULT_REFRESH_SECS);
            tx.execute(
                "UPDATE calendar_subscription SET etag = ?2, last_modified = ?3, fetched_at = ?4,
                    next_fetch_at = ?5, refresh_secs = ?6, error = NULL
                 WHERE calendar_id = ?1",
                params![calendar_id, etag, last_modified, now, now + wait, refresh],
            )?;
            Ok(())
        })
        .context("save the subscribed calendar")
    }
}

/// Enough to keep two calendars made in the same second apart.
fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Only Google says which guest is the user. Elsewhere it is the guest with the address of the
/// calendar's account, or else with any address the user has here.
pub(super) fn find_own_answer(tx: &rusqlite::Transaction, event_id: i64) -> Result<()> {
    tx.execute(
        "UPDATE attendee SET is_self = 1 WHERE id = (
            SELECT a.id FROM attendee a
            JOIN event e ON e.id = a.event_id
            JOIN calendar c ON c.id = e.calendar_id
            JOIN account owner ON owner.id = c.account_id
            WHERE a.event_id = ?1 AND c.provider != 'google'
              AND NOT EXISTS (SELECT 1 FROM attendee WHERE event_id = ?1 AND is_self = 1)
              AND (EXISTS (SELECT 1 FROM account WHERE address = a.email COLLATE NOCASE)
                OR EXISTS (SELECT 1 FROM identity WHERE address = a.email COLLATE NOCASE))
            ORDER BY owner.address = a.email COLLATE NOCASE DESC, a.id LIMIT 1)",
        [event_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(uid: &str, start: i64) -> CalendarEvent {
        CalendarEvent {
            remote_id: uid.into(),
            ical_uid: Some(uid.into()),
            summary: Some(uid.into()),
            start_utc: Some(start),
            end_utc: Some(start + 3600),
            ..Default::default()
        }
    }

    #[test]
    fn local_calendars_need_no_account_and_take_events_directly() {
        let store = Store::open_in_memory().unwrap();
        assert!(!store.has_remote_accounts().unwrap());
        let id = store
            .create_local_calendar("Personal", Some(2), 10)
            .unwrap();
        let calendar = store.calendar_by_id(id).unwrap().unwrap();
        assert_eq!(calendar.provider, LOCAL_PROVIDER);
        assert_eq!(calendar.swatch, Some(2));
        assert!(!calendar.info.read_only);
        // The local account is made once and reused.
        let again = store.create_local_calendar("Work", None, 11).unwrap();
        assert_eq!(
            store.calendar_by_id(again).unwrap().unwrap().account_id,
            calendar.account_id
        );
        assert!(!store.has_remote_accounts().unwrap());

        let event_id = store.put_local_event(id, &event("a", 1_000)).unwrap();
        let mut exception = event("a-moved", 5_000);
        exception.recurring_event_id = Some("a".into());
        exception.original_start = Some("4000".into());
        store.put_local_event(id, &exception).unwrap();
        assert_eq!(store.events_in_calendar(id).unwrap().len(), 2);
        assert_eq!(store.event_exceptions(id, "a").unwrap().len(), 1);
        assert!(store.calendar_uids(id).unwrap().contains("a"));
        store.delete_local_event(event_id).unwrap();
        assert!(store.events_in_calendar(id).unwrap().is_empty());

        store.rename_calendar(id, "Home").unwrap();
        assert_eq!(
            store
                .calendar_by_id(id)
                .unwrap()
                .unwrap()
                .info
                .name
                .as_deref(),
            Some("Home")
        );
        store.delete_local_calendar(id).unwrap();
        assert!(store.calendar_by_id(id).unwrap().is_none());
    }

    #[test]
    fn events_are_found_by_title_place_notes_and_people() {
        let store = Store::open_in_memory().unwrap();
        let id = store.create_local_calendar("Personal", None, 10).unwrap();
        let mut lunch = event("lunch", 10_000);
        lunch.summary = Some("Lunch with Sam".into());
        lunch.location = Some("Dishoom, Covent Garden".into());
        let lunch = store.put_local_event(id, &lunch).unwrap();
        let mut review = event("review", 50_000);
        review.summary = Some("Design review".into());
        review.description = Some("Bring the café sketches".into());
        let review = store.put_local_event(id, &review).unwrap();
        store
            .replace_event_attendees(
                review,
                &[crate::store::AttendeeRow {
                    id: 0,
                    event_id: review,
                    email: "priya@example.com".into(),
                    display_name: Some("Priya Shah".into()),
                    role: "required".into(),
                    status: "accepted".into(),
                    is_self: false,
                }],
            )
            .unwrap();
        let found = |text: &str| {
            store
                .search_events(text, 0, 10)
                .unwrap()
                .into_iter()
                .map(|hit| hit.event_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(found("lun"), [lunch]);
        assert_eq!(found("dishoom"), [lunch]);
        assert_eq!(found("cafe"), [review]);
        assert_eq!(found("priya"), [review]);
        assert_eq!(found("shah design"), [review]);
        assert_eq!(
            store.search_event_titles("lunch sam", 0, 10).unwrap()[0].event_id,
            lunch
        );
        assert!(
            store
                .search_event_titles("dishoom", 0, 10)
                .unwrap()
                .is_empty()
        );
        assert!(found("\"").is_empty());
        // Nearest to now first.
        let mut later = event("lunch-2", 90_000);
        later.summary = Some("Lunch again".into());
        let later = store.put_local_event(id, &later).unwrap();
        assert_eq!(
            store.search_events("lunch", 80_000, 10).unwrap()[0].event_id,
            later
        );
        // Edits and deletes keep the index current.
        store.replace_event_attendees(review, &[]).unwrap();
        assert!(found("priya").is_empty());
        store.delete_local_event(lunch).unwrap();
        assert_eq!(found("lunch"), [later]);
    }

    #[test]
    fn provider_metadata_and_local_event_colour_have_separate_storage() {
        let store = Store::open_in_memory().unwrap();
        let calendar_id = store.create_local_calendar("Personal", None, 10).unwrap();
        let mut event = event("meeting", 20_000);
        event.conference_url = Some("https://meet.google.com/abc-defg-hij".into());
        event.provider_color = Some("6".into());
        let id = store.put_local_event(calendar_id, &event).unwrap();
        store.set_event_color(id, Some("swatch:1")).unwrap();
        event.provider_color = None;
        store.accept_calendar_write(id, &event).unwrap();
        let row = store.event_by_id(id).unwrap().unwrap();
        assert_eq!(row.event.conference_url, event.conference_url);
        assert_eq!(row.event.provider_color, None);
        assert_eq!(row.color.as_deref(), Some("swatch:1"));
    }

    #[test]
    fn a_provider_calendar_is_renamed_on_this_computer_only() {
        let store = Store::open_in_memory().unwrap();
        let account = store.insert_account("gmail", "a@b.c", None, 0).unwrap();
        let batch = crate::calendar::CalendarBatch {
            calendars: vec![crate::calendar::CalendarInfo {
                remote_id: "primary".into(),
                name: Some("a@b.c".into()),
                selected: true,
                subscribed: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .apply_calendar_discovery(account, "google", &batch, 0)
            .unwrap();
        let id = store.calendars_for_account(account).unwrap()[0].id;
        store.rename_calendar(id, "Work").unwrap();
        // Discovery refreshes the provider's name; the local one still wins.
        store
            .apply_calendar_discovery(account, "google", &batch, 1)
            .unwrap();
        assert_eq!(
            store
                .calendar_by_id(id)
                .unwrap()
                .unwrap()
                .info
                .name
                .as_deref(),
            Some("Work")
        );
        assert!(store.delete_local_calendar(id).is_err());
        assert!(store.has_remote_accounts().unwrap());
    }

    #[test]
    fn a_subscription_replaces_its_events_and_schedules_the_next_refresh() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .create_calendar_subscription("https://example.test/h.ics", "", 100)
            .unwrap();
        assert_eq!(
            store
                .create_calendar_subscription("https://example.test/h.ics", "", 100)
                .unwrap(),
            id
        );
        assert!(store.calendar_by_id(id).unwrap().unwrap().info.read_only);
        assert_eq!(
            store.due_calendar_subscriptions(100, false).unwrap().len(),
            1
        );

        store
            .apply_subscription_events(
                id,
                &[event("x", 1), event("y", 2)],
                Some("Holidays"),
                Some("\"v1\""),
                None,
                None,
                100,
            )
            .unwrap();
        let first_x = store.events_in_calendar(id).unwrap()[0].id;
        store
            .apply_subscription_events(id, &[event("x", 1)], None, Some("\"v2\""), None, None, 200)
            .unwrap();
        let events = store.events_in_calendar(id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, first_x, "an unchanged UID keeps its row");
        let calendar = store.calendar_by_id(id).unwrap().unwrap();
        assert_eq!(calendar.info.name.as_deref(), Some("Holidays"));
        let subscription = store.calendar_subscription(id).unwrap().unwrap();
        assert_eq!(subscription.etag.as_deref(), Some("\"v2\""));
        assert_eq!(subscription.next_fetch_at, 200 + DEFAULT_REFRESH_SECS);
        assert!(
            store
                .due_calendar_subscriptions(300, false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.due_calendar_subscriptions(300, true).unwrap().len(),
            1
        );

        store
            .record_subscription_check(id, Some("The site answered 500"), None, 400)
            .unwrap();
        let subscription = store.calendar_subscription(id).unwrap().unwrap();
        assert_eq!(subscription.error.as_deref(), Some("The site answered 500"));
        assert_eq!(subscription.next_fetch_at, 400 + 6 * 60 * 60);
        store.delete_local_calendar(id).unwrap();
        assert!(store.calendar_subscription(id).unwrap().is_none());
    }
}
