//! Date-oriented reminder views, saved queries, and completion history (C4).

use std::collections::HashMap;

use chrono::{Days, NaiveDate};

use super::*;
use crate::reminder_filter::{self, Fields};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedReminderFilter {
    pub id: i64,
    pub name: String,
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReminderSearchHit {
    pub id: i64,
    pub title: String,
    pub due: Option<Due>,
    pub completed: bool,
}

pub(super) fn search_query(input: &str) -> String {
    input
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(|word| format!("{}*", super::super::quote_fts(word)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn text_match(query: &str, title: &str, notes: Option<&str>) -> bool {
    let fields = format!("{title} {}", notes.unwrap_or_default()).to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|word| fields.contains(word))
}

impl Store {
    /// Use a widened SQLite range for zoned dues, then do the final cut in the viewing zone.
    /// The offset between two IANA zones can exceed one civil day.
    pub fn reminders_in_view(
        &self,
        list: &ReminderList,
        include_done: bool,
        today: NaiveDate,
        timezone: &str,
    ) -> Result<Vec<Reminder>> {
        let widen = Days::new(2);
        let local_day = |item: &Reminder| item.due.as_ref().map(|due| due.in_zone(timezone).date);
        let items = match list {
            ReminderList::Today(day) => {
                let broad =
                    ReminderList::Today(day.checked_add_days(widen).unwrap_or(NaiveDate::MAX));
                self.reminders(&broad, include_done)?
                    .into_iter()
                    .filter(|item| local_day(item).is_some_and(|on| on <= *day))
                    .collect()
            }
            ReminderList::Upcoming(start, end) | ReminderList::Between(start, end) => {
                let broad = ReminderList::Between(
                    start.checked_sub_days(widen).unwrap_or(NaiveDate::MIN),
                    end.checked_add_days(widen).unwrap_or(NaiveDate::MAX),
                );
                self.reminders(&broad, include_done)?
                    .into_iter()
                    .filter(|item| local_day(item).is_some_and(|on| *start <= on && on < *end))
                    .collect()
            }
            ReminderList::SavedFilter(id) => {
                let Some(filter) = self
                    .saved_reminder_filters()?
                    .into_iter()
                    .find(|filter| filter.id == *id)
                else {
                    return Ok(Vec::new());
                };
                let expression = reminder_filter::parse(&filter.query)?;
                let projects: HashMap<_, _> = self
                    .projects(false)?
                    .into_iter()
                    .map(|p| (p.id, p.name))
                    .collect();
                self.reminders(&ReminderList::All, include_done)?
                    .into_iter()
                    .filter(|item| item.project_id.is_none_or(|id| projects.contains_key(&id)))
                    .filter(|item| {
                        expression.matches(
                            &Fields {
                                due: local_day(item),
                                priority: item.priority,
                                project: item
                                    .project_id
                                    .and_then(|id| projects.get(&id).map(String::as_str)),
                                labels: &item.labels,
                            },
                            today,
                        )
                    })
                    .collect()
            }
            _ => self.reminders(list, include_done)?,
        };
        Ok(items)
    }

    pub fn saved_reminder_filters(&self) -> Result<Vec<SavedReminderFilter>> {
        self.with_db(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name, query FROM saved_reminder_filter ORDER BY name, id",
            )?;
            Ok(stmt
                .query_map([], |row| {
                    Ok(SavedReminderFilter {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        query: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn save_reminder_filter(&self, id: Option<i64>, name: &str, query: &str) -> Result<i64> {
        if name.trim().is_empty() {
            bail!("Name this filter before saving it.");
        }
        reminder_filter::parse(query)?;
        self.with_db(|conn| match id {
            None => Ok(conn.query_row(
                "INSERT INTO saved_reminder_filter (name, query) VALUES (?1, ?2) RETURNING id",
                params![name.trim(), query.trim()],
                |row| row.get(0),
            )?),
            Some(id) => {
                conn.execute(
                    "UPDATE saved_reminder_filter SET name = ?2, query = ?3 WHERE id = ?1",
                    params![id, name.trim(), query.trim()],
                )?;
                Ok(id)
            }
        })
    }

    pub fn delete_reminder_filter(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM saved_reminder_filter WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    pub fn search_reminders(&self, query: &str, limit: usize) -> Result<Vec<ReminderSearchHit>> {
        let query = search_query(query);
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        self.with_db(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT r.id, r.title, r.due_date, r.due_minute, r.due_tz, r.completed_at IS NOT NULL
                 FROM reminder_item_fts JOIN reminder_item r ON r.id = reminder_item_fts.rowid
                 WHERE reminder_item_fts MATCH ?1{ACTIVE_PROJECT}
                 ORDER BY r.completed_at IS NOT NULL, bm25(reminder_item_fts, 5., 1.), r.id DESC LIMIT ?2"
            ))?;
            Ok(stmt.query_map(params![query, limit as i64], |row| Ok(ReminderSearchHit {
                id: row.get(0)?, title: row.get(1)?,
                due: parse_date(row.get(2)?).map(|date| Due {
                    date, minute: row.get(3).ok().flatten(), tz: row.get(4).ok().flatten(),
                }),
                completed: row.get(5)?,
            }))?.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Apply a one-off due-date change to the selected items. The recurrence seed and position
    /// remain untouched. The same implementation handles keyboard postponement and dragging.
    pub fn postpone_reminders(
        &self,
        ids: &[i64],
        date: NaiveDate,
        timezone: &str,
    ) -> Result<ReminderSnapshot> {
        self.transaction(|tx| reschedule(tx, ids, date, timezone))
    }

    /// Today can move all overdue work together, with one undo.
    pub fn reschedule_overdue(
        &self,
        today: NaiveDate,
        on: NaiveDate,
        timezone: &str,
    ) -> Result<ReminderSnapshot> {
        self.transaction(|tx| {
            let limit = today
                .checked_add_days(Days::new(2))
                .unwrap_or(NaiveDate::MAX);
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM reminder_item r WHERE r.completed_at IS NULL
                 AND r.due_date <= ?1{ACTIVE_PROJECT}"
            ))?;
            let mut ids = Vec::new();
            for item in stmt.query_map([date_text(limit)], reminder_row)? {
                let item = item?;
                if item
                    .due
                    .is_some_and(|due| due.in_zone(timezone).date < today)
                {
                    ids.push(item.id);
                }
            }
            reschedule(tx, &ids, on, timezone)
        })
    }

    pub fn reminder_history(&self, query: &str) -> Result<Vec<ReminderCompletion>> {
        self.reminder_history_since(query, i64::MIN)
    }

    pub fn reminder_history_since(
        &self,
        query: &str,
        since: i64,
    ) -> Result<Vec<ReminderCompletion>> {
        self.with_db(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {COMPLETION_COLUMNS} FROM reminder_completion WHERE completed_at >= ?1 ORDER BY completed_at DESC, id DESC"
            ))?;
            let rows = stmt.query_map([since], completion_row)?;
            let mut matches = Vec::new();
            for entry in rows {
                let entry = entry?;
                if text_match(query, &entry.title, entry.notes.as_deref()) {
                    matches.push(entry);
                }
            }
            Ok(matches)
        })
    }

    /// Prune the history display only. Series COUNT does not depend on retained history.
    pub fn prune_reminder_history(&self, before: i64) -> Result<usize> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "DELETE FROM reminder_completion WHERE completed_at < ?1",
                [before],
            )?)
        })
    }

    /// Reopen the latest completion in place when it still belongs to the current series;
    /// reopening older history creates an independent one-off so later completions stay put.
    pub fn reopen_reminder_completion(
        &self,
        id: i64,
        now: i64,
    ) -> Result<(ReminderSnapshot, Option<i64>)> {
        self.transaction(|tx| {
            let entry = tx.query_row(
                &format!("SELECT {COMPLETION_COLUMNS} FROM reminder_completion WHERE id = ?1"),
                [id],
                completion_row,
            )?;
            let mut before = snapshot(tx, &[entry.reminder_id])?;
            let Some(mut reminder) = before
                .reminders
                .iter()
                .find(|r| r.id == entry.reminder_id)
                .cloned()
            else {
                // When there is no live item, reopen the historical snapshot in the Inbox.
                let new_id = allocate_id(tx, "reminder_last_id")?;
                let due = entry.due.as_ref();
                tx.execute(
                    "INSERT INTO reminder_item (id, title, notes, sort_order, due_date, due_minute, due_tz, created_at)
                     VALUES (?1, ?2, ?3, (SELECT coalesce(max(sort_order), 0) + 1 FROM reminder_item),
                             ?4, ?5, ?6, ?7)",
                    params![new_id, entry.title, entry.notes, due.map(|d| date_text(d.date)),
                        due.and_then(|d| d.minute), due.and_then(|d| d.tz.as_deref()), now],
                )?;
                tx.execute("DELETE FROM reminder_completion WHERE id = ?1", [id])?;
                before.history.push(entry);
                return Ok((before, Some(new_id)));
            };
            let latest: Option<i64> = tx.query_row(
                "SELECT max(id) FROM reminder_completion WHERE reminder_id = ?1",
                [entry.reminder_id],
                |row| row.get(0),
            )?;
            let reopen_in_place = latest == Some(id)
                && if entry.final_occurrence {
                    reminder.completed_at == Some(entry.completed_at)
                } else {
                    !reminder.is_done()
                        && reminder.repeat.is_some()
                        && reminder.recurrence.index == entry.occurrence.saturating_add(1)
                };
            let created = if reopen_in_place {
                reminder.completed_at = None;
                reminder.due = entry.due;
                reminder.recurrence.scheduled = entry.scheduled;
                reminder.recurrence.index = entry.occurrence;
                None
            } else {
                reminder.id = allocate_id(tx, "reminder_last_id")?;
                reminder.title = entry.title;
                reminder.notes = entry.notes;
                reminder.created_at = now;
                reminder.due = entry.due;
                reminder.completed_at = None;
                reminder.repeat = None;
                reminder.absolute_alerts.clear();
                reminder.recurrence = RecurrencePosition::default();
                reminder.parent_id = None;
                Some(reminder.id)
            };
            write_reminder(tx, &reminder)?;
            tx.execute("DELETE FROM reminder_completion WHERE id = ?1", [id])?;
            Ok((before, created))
        })
    }

    pub fn undo_reopened_completion(
        &self,
        before: &ReminderSnapshot,
        created: Option<i64>,
    ) -> Result<()> {
        self.transaction(|tx| {
            if let Some(id) = created {
                tx.execute("DELETE FROM reminder_item WHERE id = ?1", [id])?;
            }
            restore(tx, before)
        })
    }
}

fn reschedule(
    conn: &Connection,
    ids: &[i64],
    date: NaiveDate,
    timezone: &str,
) -> Result<ReminderSnapshot> {
    let before = snapshot(conn, ids)?;
    let mut stmt = conn.prepare_cached(
        "UPDATE reminder_item SET due_date = ?2, due_minute = ?3, due_tz = ?4,
         repeat_anchor = coalesce(repeat_anchor, CASE WHEN rrule IS NOT NULL THEN coalesce(due_date, ?2) END),
         scheduled_date = coalesce(scheduled_date, CASE WHEN rrule IS NOT NULL THEN coalesce(due_date, ?2) END)
         WHERE id = ?1 AND completed_at IS NULL"
    )?;
    for item in &before.reminders {
        if !ids.contains(&item.id) || item.is_done() {
            continue;
        }
        let due = item
            .due
            .as_ref()
            .map_or_else(|| Due::on(date), |due| due.on_view_date(date, timezone));
        stmt.execute(params![item.id, date_text(due.date), due.minute, due.tz])?;
    }
    Ok(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
    }

    #[test]
    fn postponing_preserves_the_biweekly_anchor_count_time_and_zone() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Pay contractors".into(),
                    due: Some(Due {
                        date: date(7),
                        minute: Some(16 * 60),
                        tz: Some("Asia/Tokyo".into()),
                    }),
                    repeat: Some(Repeat {
                        rrule: "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,TH;COUNT=4".into(),
                        from_completion: false,
                    }),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        store
            .postpone_reminders(&[id], date(8), "America/Chicago")
            .unwrap();
        assert_eq!(
            store
                .reminder(id)
                .unwrap()
                .unwrap()
                .due
                .unwrap()
                .in_zone("America/Chicago")
                .date,
            date(8)
        );
        for (done, next) in [(8, 10), (10, 21), (21, 24)] {
            let Completion::Moved(due) = store
                .complete_reminder(id, i64::from(done), date(done))
                .unwrap()
            else {
                panic!("expected more occurrences");
            };
            assert_eq!(
                (due.date, due.minute, due.tz.as_deref()),
                (date(next), Some(960), Some("Asia/Tokyo"))
            );
        }
        assert_eq!(
            store.complete_reminder(id, 24, date(24)).unwrap(),
            Completion::Done
        );
        assert_eq!(store.reminder_history("pay contractors").unwrap().len(), 4);
        assert_eq!(store.reminders(&ReminderList::All, true).unwrap().len(), 1);
    }

    #[test]
    fn completion_count_survives_history_pruning_and_the_latest_occurrence_can_reopen() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Water plants".into(),
                    due: Some(Due::on(date(4))),
                    repeat: Some(Repeat {
                        rrule: "FREQ=DAILY;INTERVAL=3;COUNT=2".into(),
                        from_completion: true,
                    }),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        assert_eq!(
            store.complete_reminder(id, 5, date(7)).unwrap(),
            Completion::Moved(Due::on(date(10)))
        );
        assert_eq!(store.prune_reminder_history(6).unwrap(), 1);
        assert_eq!(
            store.complete_reminder(id, 10, date(10)).unwrap(),
            Completion::Done
        );
        let entry = &store.reminder_history("plants").unwrap()[0];
        let (before, created) = store.reopen_reminder_completion(entry.id, 11).unwrap();
        assert_eq!(created, None);
        assert!(!store.reminder(id).unwrap().unwrap().is_done());
        store.undo_reopened_completion(&before, created).unwrap();
        assert!(store.reminder(id).unwrap().unwrap().is_done());
    }

    #[test]
    fn older_history_can_reopen_without_rewinding_the_series_and_survives_deletion() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Check seedlings".into(),
                    notes: Some("Flat B".into()),
                    due: Some(Due::at(date(4), 600)),
                    repeat: Some(Repeat {
                        rrule: "FREQ=DAILY".into(),
                        from_completion: false,
                    }),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        for day in [4, 5] {
            store
                .complete_reminder(id, i64::from(day), date(day))
                .unwrap();
        }
        let entries = store.reminder_history("Flat B").unwrap();
        let older = entries[1].id;
        let (before, new) = store.reopen_reminder_completion(older, 12).unwrap();
        let reopened = store.reminder(new.unwrap()).unwrap().unwrap();
        assert_eq!(reopened.due, Some(Due::at(date(4), 600)));
        assert!(reopened.repeat.is_none());
        assert_eq!(
            store.reminder(id).unwrap().unwrap().due,
            Some(Due::at(date(6), 600))
        );
        store.undo_reopened_completion(&before, new).unwrap();
        assert_eq!(store.reminder_history("Flat B").unwrap(), entries);

        store.delete_reminders(&[id]).unwrap();
        assert_eq!(store.reminder_history("Flat B").unwrap(), entries);
        let (before, new) = store.reopen_reminder_completion(older, 13).unwrap();
        let reopened = store.reminder(new.unwrap()).unwrap().unwrap();
        assert_eq!(reopened.title, "Check seedlings");
        assert_eq!(reopened.due, Some(Due::at(date(4), 600)));
        assert!(reopened.project_id.is_none() && reopened.completed_at.is_none());
        store.undo_reopened_completion(&before, new).unwrap();
        assert_eq!(store.reminder_history("Flat B").unwrap(), entries);
        assert_eq!(store.prune_reminder_history(5).unwrap(), 1);
        assert_eq!(store.reminder_history("Flat B").unwrap(), entries[..1]);
    }

    #[test]
    fn reschedule_overdue_uses_the_viewing_date_and_is_one_undo() {
        let store = Store::open_in_memory().unwrap();
        let overnight = store
            .insert_reminder(
                &NewReminder {
                    title: "Check handover".into(),
                    due: Some(Due {
                        date: date(5),
                        minute: Some(0),
                        tz: Some("Asia/Tokyo".into()),
                    }),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let today = store
            .insert_reminder(
                &NewReminder {
                    title: "Today".into(),
                    due: Some(Due::on(date(5))),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let before = store
            .reschedule_overdue(date(5), date(6), "America/Chicago")
            .unwrap();
        assert_eq!(before.reminders.len(), 1);
        assert_eq!(
            store
                .reminder(overnight)
                .unwrap()
                .unwrap()
                .due
                .unwrap()
                .in_zone("America/Chicago")
                .date,
            date(6)
        );
        assert_eq!(
            store.reminder(today).unwrap().unwrap().due.unwrap().date,
            date(5)
        );
        store.restore_reminders(&before).unwrap();
        assert_eq!(
            store
                .reminder(overnight)
                .unwrap()
                .unwrap()
                .due
                .unwrap()
                .in_zone("America/Chicago")
                .date,
            date(4)
        );
    }

    #[test]
    fn search_and_saved_filters_are_live_and_resolve_dates_when_opened() {
        let store = Store::open_in_memory().unwrap();
        let work = store.insert_project("Work", None, None, 0).unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Crème brûlée".into(),
                    notes: Some("Refill the torch".into()),
                    project_id: Some(work),
                    labels: vec!["deep".into()],
                    priority: Some(1),
                    due: Some(Due::on(date(4))),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        assert_eq!(store.search_reminders("creme torch", 8).unwrap()[0].id, id);
        let filter = store
            .save_reminder_filter(None, "Focus", "today & p1 & #Work & @deep")
            .unwrap();
        let list = ReminderList::SavedFilter(filter);
        assert_eq!(
            store
                .reminders_in_view(&list, false, date(4), "UTC")
                .unwrap()[0]
                .id,
            id
        );
        assert!(
            store
                .reminders_in_view(&list, false, date(5), "UTC")
                .unwrap()
                .is_empty()
        );
        store.delete_reminders(&[id]).unwrap();
        assert!(store.search_reminders("torch", 8).unwrap().is_empty());
    }
}
