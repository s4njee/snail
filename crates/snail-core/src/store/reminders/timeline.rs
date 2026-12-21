//! Occurrence-level Timeline placement, its tray, and the once-a-day planning entry point.

use super::*;

#[derive(Default, Clone, Debug)]
pub struct TimelineTray {
    pub unscheduled: Vec<Reminder>,
    pub overdue: Vec<Reminder>,
    pub inbox: Vec<Reminder>,
    pub blocks: Vec<TimeBlockLink>,
    pub mail: Vec<TimelineMail>,
}

#[derive(Clone, Debug)]
pub struct TimelineMail {
    pub id: i64,
    pub subject: String,
    pub sender: Option<String>,
    pub message_key: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TimeBlockLink {
    pub reminder_id: i64,
    pub occurrence: u32,
    pub event_id: i64,
    pub start_utc: i64,
}

impl Store {
    pub fn message_reply_mark(&self, id: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM message_reply_mark WHERE message_id = ?1)",
                [id],
                |row| row.get(0),
            )?)
        })
    }

    pub fn toggle_message_reply_mark(&self, id: i64) -> Result<bool> {
        self.transaction(|tx| {
            if tx.execute("DELETE FROM message_reply_mark WHERE message_id = ?1", [id])? != 0 {
                return Ok(false);
            }
            tx.execute("INSERT INTO message_reply_mark VALUES (?1)", [id])?;
            Ok(true)
        })
    }

    pub fn timeline_mail(&self, day: NaiveDate, zone: &str) -> Result<Vec<TimelineMail>> {
        let Some(start) = Due::at(day, 0).instant(zone) else {
            return Ok(Vec::new());
        };
        let Some(end) = day
            .succ_opt()
            .and_then(|date| Due::at(date, 0).instant(zone))
        else {
            return Ok(Vec::new());
        };
        self.with_db(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT m.id, coalesce(m.subject, '(No subject)'), coalesce(m.from_name, m.from_addr), m.message_id
                 FROM message m LEFT JOIN mailbox b ON b.id = m.mailbox_id
                 WHERE m.date >= ?1 AND m.date < ?2 AND coalesce(b.kind, '') NOT IN ('trash','spam','junk')
                   AND (m.flagged = 1 OR m.starred = 1 OR m.id IN (SELECT message_id FROM message_reply_mark))
                 ORDER BY m.date DESC, m.id DESC",
            )?;
            Ok(stmt.query_map(params![start, end], |row| Ok(TimelineMail {
                id: row.get(0)?, subject: row.get(1)?, sender: row.get(2)?, message_key: row.get(3)?,
            }))?.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Create one explicitly requested busy event and record the occurrence link atomically.
    /// This is separate from the event a reminder was originally captured from.
    pub fn block_reminder_time(
        &self,
        reminder_id: i64,
        calendar_id: i64,
        zone: &str,
        default_minutes: u32,
        now: i64,
    ) -> Result<i64> {
        use crate::calendar::{CalendarEvent, CalendarWrite};
        let calendar = self
            .calendar_by_id(calendar_id)?
            .ok_or_else(|| anyhow::anyhow!("That calendar no longer exists."))?;
        self.transaction(|tx| {
            let writable: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM calendar WHERE id = ?1 AND subscribed = 1 AND read_only = 0)",
                [calendar_id], |row| row.get(0),
            )?;
            anyhow::ensure!(writable, "Choose a writable calendar.");
            let item = tx.query_row(&format!("SELECT {COLUMNS} FROM reminder_item r WHERE r.id = ?1 AND completed_at IS NULL{ACTIVE_PROJECT}"), [reminder_id], reminder_row)
                .optional()?.ok_or_else(|| anyhow::anyhow!("That reminder is no longer open."))?;
            if let Some(id) = tx.query_row(
                "SELECT event_id FROM reminder_time_block WHERE reminder_id = ?1 AND occurrence = ?2",
                params![reminder_id, item.recurrence.index], |row| row.get(0),
            ).optional()? {
                return Ok(id);
            }
            let due = item.due.as_ref().ok_or_else(|| anyhow::anyhow!("Place the reminder before blocking time."))?;
            let start = due.instant(zone).ok_or_else(|| anyhow::anyhow!("Place the reminder before blocking time."))?;
            let length = item.duration_minutes.unwrap_or(default_minutes).clamp(1, 1440);
            let uid = format!("{now:x}-{:016x}", rand::random::<u64>());
            let mut event = CalendarEvent {
                remote_id: format!("local-{uid}"),
                ical_uid: Some(format!("{uid}@snail.local")),
                summary: Some(item.title),
                // Do not copy potentially private notes, reminders, or invitees to a shared calendar.
                start_utc: Some(start), end_utc: Some(start + i64::from(length) * 60),
                tz: Some(due.tz.clone().unwrap_or_else(|| zone.to_string())), sequence: Some(0),
                ..Default::default()
            };
            event.raw_ical = Some(crate::ical::serialize_event(&event)?);
            let event_id = super::super::upsert_calendar_event(tx, calendar_id, &event, false)?;
            if calendar.provider != super::super::LOCAL_PROVIDER {
                let key = format!("event:{}:block", event.remote_id);
                let write = CalendarWrite::Put { calendar: calendar.info.clone(), event, base_etag: None };
                tx.execute(
                    "INSERT INTO pending_op (account_id, target_kind, target_id, operation, payload_json,
                         idempotency_key, attempts, state, created_at, updated_at)
                     VALUES (?1, 'event', ?2, 'calendar_put', ?3, ?4, 0, 'pending', ?5, ?5)",
                    params![calendar.account_id, event_id, serde_json::to_string(&write)?, key, now],
                )?;
            }
            tx.execute("INSERT INTO reminder_time_block VALUES (?1, ?2, ?3)",
                params![reminder_id, item.recurrence.index, event_id])?;
            Ok(event_id)
        })
    }

    /// The original reminder for a busy time block, for opening the link on the Timeline.
    pub fn time_block_reminder(&self, event_id: i64) -> Result<Option<i64>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT reminder_id FROM reminder_time_block WHERE event_id = ?1",
                    [event_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn timeline_tray(
        &self,
        day: NaiveDate,
        today: NaiveDate,
        zone: &str,
    ) -> Result<TimelineTray> {
        let mut tray = TimelineTray::default();
        // Only read the due range and the inbox, never the entire reminder inventory.
        for item in
            self.reminders_in_view(&ReminderList::Today(day.max(today)), false, today, zone)?
        {
            let Some(due) = item.due.as_ref().map(|due| due.in_zone(zone)) else {
                continue;
            };
            if due.date == day && due.minute.is_none() {
                tray.unscheduled.push(item);
            } else if due.date != day && due.date < today {
                tray.overdue.push(item);
            }
        }
        tray.inbox = self
            .reminders(&ReminderList::Inbox, false)?
            .into_iter()
            .filter(|item| item.due.is_none())
            .collect();
        // Preserve navigation even if one half moved to another date or the event's calendar
        // is hidden. Widen the reminder date range for zones far from the viewer.
        let low = day
            .checked_sub_days(chrono::Days::new(2))
            .unwrap_or(NaiveDate::MIN);
        let high = day
            .checked_add_days(chrono::Days::new(3))
            .unwrap_or(NaiveDate::MAX);
        let start = Due::at(day, 0).instant(zone).unwrap_or(i64::MIN);
        let end = day
            .succ_opt()
            .and_then(|date| Due::at(date, 0).instant(zone))
            .unwrap_or(i64::MAX);
        tray.blocks = self.with_db(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT b.reminder_id, b.occurrence, b.event_id, e.start_utc
                 FROM reminder_time_block b JOIN event e ON e.id = b.event_id
                 JOIN reminder_item r ON r.id = b.reminder_id
                 WHERE e.start_utc IS NOT NULL AND ((e.start_utc < ?2 AND e.end_utc > ?1)
                    OR (r.due_date >= ?3 AND r.due_date < ?4 AND b.occurrence = r.occurrence_index))",
            )?;
            Ok(stmt.query_map(params![start, end, date_text(low), date_text(high)], |row| Ok(TimeBlockLink {
                reminder_id: row.get(0)?, occurrence: row.get(1)?, event_id: row.get(2)?, start_utc: row.get(3)?,
            }))?.collect::<rusqlite::Result<_>>()?)
        })?;
        Ok(tray)
    }

    /// Give this occurrence a displayed day and time (or put it back in the untimed tray).
    /// Unlike editing a repeating reminder, it does not change later occurrences' schedule.
    pub fn place_timeline_reminders(
        &self,
        ids: &[i64],
        day: NaiveDate,
        minute: Option<u16>,
        zone: &str,
        duration: Option<u32>,
    ) -> Result<ReminderSnapshot> {
        anyhow::ensure!(
            minute.is_none_or(|minute| minute < 1440),
            "Choose a time on this day."
        );
        anyhow::ensure!(
            zone.parse::<chrono_tz::Tz>().is_ok(),
            "Unknown calendar time zone."
        );
        anyhow::ensure!(
            duration.is_none_or(|duration| duration > 0),
            "Choose a positive duration."
        );
        self.transaction(|tx| {
            let before = snapshot(tx, ids)?;
            for item in before
                .reminders
                .iter()
                .filter(|item| !item.is_done() && ids.contains(&item.id))
            {
                let due = minute.map_or_else(
                    || Due::on(day),
                    |minute| {
                        let due = Due {
                            date: day,
                            minute: Some(minute),
                            tz: Some(zone.into()),
                        };
                        item.due
                            .as_ref()
                            .and_then(|existing| existing.tz.as_deref())
                            .map_or(due.clone(), |saved| due.in_zone(saved))
                    },
                );
                let mut placed = item.clone();
                if placed.repeat.is_some() && placed.recurrence.anchor.is_none() {
                    placed.recurrence = RecurrencePosition::starting(Some(&due));
                }
                placed.due = Some(due);
                if let Some(duration) = duration {
                    placed.duration_minutes = Some(duration);
                }
                write_reminder(tx, &placed)?;
            }
            Ok(before)
        })
    }

    /// Claim one optional notification per civil day. Opening the planner manually suppresses it.
    pub fn claim_day_plan_notice(&self, day: NaiveDate) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "INSERT INTO day_plan (day, notified) VALUES (?1, 1)
             ON CONFLICT(day) DO UPDATE SET notified = 1 WHERE notified = 0 AND opened = 0",
                [date_text(day)],
            )? != 0)
        })
    }

    /// Independent from the optional day-planning prompt, and durable across restarts.
    pub fn claim_morning_summary(&self, day: NaiveDate) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "INSERT INTO day_plan (day, summarized) VALUES (?1, 1)
                 ON CONFLICT(day) DO UPDATE SET summarized = 1 WHERE summarized = 0",
                [date_text(day)],
            )? != 0)
        })
    }

    pub fn has_morning_summary(&self, day: NaiveDate) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT summarized FROM day_plan WHERE day = ?1",
                    [date_text(day)],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(false))
        })
    }

    /// Opening, skipping or closing the planner consumes the offer until the next civil day.
    pub fn claim_day_plan_open(&self, day: NaiveDate) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "INSERT INTO day_plan (day, opened) VALUES (?1, 1)
             ON CONFLICT(day) DO UPDATE SET opened = 1 WHERE opened = 0",
                [date_text(day)],
            )? != 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(n: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2027, 5, n).unwrap()
    }

    #[test]
    fn mail_tray_combines_stars_and_reply_marks_within_the_local_day() {
        use crate::store::NewMessage;
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("imap", "test@example.test", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        let spam = store.ensure_mailbox(account, "Junk", "junk").unwrap();
        let zone = "America/Chicago";
        let start = Due::at(day(5), 0).instant(zone).unwrap();
        let end = Due::at(day(6), 0).instant(zone).unwrap();
        let add = |subject, mailbox, date, starred| {
            store
                .insert_message(&NewMessage {
                    account_id: account,
                    mailbox_id: Some(mailbox),
                    date: Some(date),
                    subject: Some(subject),
                    starred,
                    ..Default::default()
                })
                .unwrap()
        };
        let star = add("star".into(), inbox, start, true);
        let reply = add("reply".into(), inbox, end - 1, false);
        add("previous day".into(), inbox, start - 1, true);
        add("tomorrow".into(), inbox, end, true);
        add("spam".into(), spam, end - 1, true);
        let ids = || {
            store
                .timeline_mail(day(5), zone)
                .unwrap()
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(), vec![star]);
        assert!(store.toggle_message_reply_mark(reply).unwrap());
        assert!(store.message_reply_mark(reply).unwrap());
        assert_eq!(ids(), vec![reply, star]);
        assert!(!store.toggle_message_reply_mark(reply).unwrap());
        assert_eq!(ids(), vec![star]);
    }

    #[test]
    fn moving_and_unscheduling_change_only_the_current_occurrences_time() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Water plants".into(),
                    due: Some(Due::on(day(5))),
                    repeat: Some(Repeat {
                        rrule: "FREQ=DAILY;COUNT=3".into(),
                        from_completion: false,
                    }),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let undo = store
            .place_timeline_reminders(&[id], day(7), Some(700), "America/Chicago", Some(45))
            .unwrap();
        let placed = store.reminder(id).unwrap().unwrap();
        assert_eq!(
            placed.due,
            Some(Due {
                date: day(7),
                minute: Some(700),
                tz: Some("America/Chicago".into())
            })
        );
        assert_eq!(placed.duration_minutes, Some(45));
        assert_eq!(placed.recurrence.scheduled, Some(day(5)));
        store
            .place_timeline_reminders(&[id], day(7), None, "America/Chicago", None)
            .unwrap();
        assert_eq!(
            store.reminder(id).unwrap().unwrap().due,
            Some(Due::on(day(7)))
        );
        store.restore_reminders(&undo).unwrap();
        assert_eq!(
            store.reminder(id).unwrap().unwrap().due,
            Some(Due::on(day(5)))
        );
        store
            .place_timeline_reminders(&[id], day(7), Some(705), "America/Chicago", None)
            .unwrap();
        assert_eq!(
            store.complete_reminder(id, 5, day(7)).unwrap(),
            Completion::Moved(Due::on(day(6)))
        );
    }

    #[test]
    fn morning_summary_is_once_per_day_and_independent_of_planning() {
        let store = Store::open_in_memory().unwrap();
        assert!(!store.has_morning_summary(day(5)).unwrap());
        assert!(store.claim_day_plan_notice(day(5)).unwrap());
        assert!(store.claim_day_plan_open(day(5)).unwrap());
        assert!(store.claim_morning_summary(day(5)).unwrap());
        assert!(store.has_morning_summary(day(5)).unwrap());
        assert!(!store.claim_morning_summary(day(5)).unwrap());
        assert!(store.claim_morning_summary(day(6)).unwrap());
        assert!(store.claim_day_plan_notice(day(6)).unwrap());
    }

    #[test]
    fn a_plan_can_be_opened_once_from_either_entry_even_after_the_notice() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.claim_day_plan_notice(day(5)).unwrap());
        assert!(!store.claim_day_plan_notice(day(5)).unwrap());
        assert!(store.claim_day_plan_open(day(5)).unwrap());
        assert!(!store.claim_day_plan_open(day(5)).unwrap());
        assert!(store.claim_day_plan_open(day(6)).unwrap());
        assert!(!store.claim_day_plan_notice(day(6)).unwrap());
    }

    #[test]
    fn busy_blocks_are_opt_in_linked_and_queue_provider_events_without_private_notes() {
        use crate::calendar::{CalendarBatch, CalendarInfo, CalendarWrite};
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "planner@example.test", None, 0)
            .unwrap();
        store
            .apply_calendar_discovery(
                account,
                "google",
                &CalendarBatch {
                    calendars: vec![CalendarInfo {
                        remote_id: "planner@example.test".into(),
                        subscribed: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let remote = store.calendars_for_account(account).unwrap()[0].id;
        let local = store.create_local_calendar("Personal", None, 0).unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Report".into(),
                    notes: Some("Private details".into()),
                    duration_minutes: Some(45),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        assert!(
            store
                .block_reminder_time(id, local, "Etc/UTC", 30, 0)
                .is_err()
        );
        store
            .place_timeline_reminders(&[id], day(5), Some(510), "Etc/UTC", None)
            .unwrap();
        assert!(store.events_in_calendar(remote).unwrap().is_empty());
        let event = store
            .block_reminder_time(id, remote, "Etc/UTC", 30, 1)
            .unwrap();
        let row = store.event_by_id(event).unwrap().unwrap();
        assert_eq!(
            row.event.end_utc.unwrap() - row.event.start_utc.unwrap(),
            45 * 60
        );
        assert_eq!(row.event.summary.as_deref(), Some("Report"));
        assert_eq!(row.event.description, None);
        assert_eq!(store.time_block_reminder(event).unwrap(), Some(id));
        assert!(store.reminder(id).unwrap().unwrap().event_id.is_none());
        let writes = store.settled_ops(account, i64::MAX, 8).unwrap();
        assert_eq!(writes.len(), 1);
        let write: CalendarWrite =
            serde_json::from_str(writes[0].payload_json.as_deref().unwrap()).unwrap();
        assert!(matches!(write,CalendarWrite::Put{event,..} if event.attendees.is_empty()));
        assert_eq!(
            store
                .block_reminder_time(id, remote, "Etc/UTC", 30, 2)
                .unwrap(),
            event
        );
        let tray = store.timeline_tray(day(5), day(5), "Etc/UTC").unwrap();
        assert_eq!(tray.blocks[0].event_id, event);
    }
}
