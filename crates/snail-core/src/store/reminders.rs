//! Reminders, projects, sections and labels. Reminders are local unless their project is explicitly linked to a task list.

use anyhow::{Result, bail};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, params};

use super::Store;
use crate::reminders::{Due, PRIORITY_NONE, Repeat, advance_repeat};

mod agenda;
mod delivery;
pub mod exchange;
mod timeline;
pub use agenda::{ReminderSearchHit, SavedReminderFilter};
pub use delivery::ReminderItemDelivery;
pub use timeline::{TimeBlockLink, TimelineMail, TimelineTray};

/// One reminder, with its labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reminder {
    pub id: i64,
    pub title: String,
    pub notes: Option<String>,
    /// `None` is the Inbox (C3.2).
    pub project_id: Option<i64>,
    pub section_id: Option<i64>,
    /// A sub-reminder's parent (C3.5).
    pub parent_id: Option<i64>,
    pub sort_order: i64,
    /// 1 (most urgent) to 4 (none).
    pub priority: u8,
    pub due: Option<Due>,
    pub start: Option<Due>,
    pub duration_minutes: Option<u32>,
    pub deadline: Option<NaiveDate>,
    pub repeat: Option<Repeat>,
    /// Alerts, as minutes before the due time (C4.6).
    pub alerts: Vec<i64>,
    pub absolute_alerts: Vec<i64>,
    pub mute_default_alert: bool,
    pub recurrence: RecurrencePosition,
    pub collapsed: bool,
    pub completed_at: Option<i64>,
    pub created_at: i64,
    /// The message it was made from (C3.9): the row, and its Message-ID header to find it again
    /// if the row is ever rebuilt.
    pub message_id: Option<i64>,
    pub message_key: Option<String>,
    /// The event it follows up (C3.10).
    pub event_id: Option<i64>,
    pub event_occurrence_start: Option<i64>,
    pub labels: Vec<String>,
}

impl Reminder {
    pub fn is_done(&self) -> bool {
        self.completed_at.is_some()
    }
}

/// The unmodified schedule, independent of the current occurrence's displayed due date.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecurrencePosition {
    pub anchor: Option<NaiveDate>,
    pub scheduled: Option<NaiveDate>,
    pub index: u32,
    pub minute: Option<u16>,
    pub timezone: Option<String>,
}

impl RecurrencePosition {
    fn starting(due: Option<&Due>) -> Self {
        Self {
            anchor: due.map(|due| due.date),
            scheduled: due.map(|due| due.date),
            index: 0,
            minute: due.and_then(|due| due.minute),
            timezone: due.and_then(|due| due.tz.clone()),
        }
    }
}

/// What a new reminder is made of: quick add's result, or a row from Mail or an event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewReminder {
    pub title: String,
    pub notes: Option<String>,
    pub project_id: Option<i64>,
    pub section_id: Option<i64>,
    pub parent_id: Option<i64>,
    /// `None` is p4.
    pub priority: Option<u8>,
    pub due: Option<Due>,
    pub start: Option<Due>,
    pub duration_minutes: Option<u32>,
    pub deadline: Option<NaiveDate>,
    pub repeat: Option<Repeat>,
    pub alerts: Vec<i64>,
    pub absolute_alerts: Vec<i64>,
    pub mute_default_alert: bool,
    pub labels: Vec<String>,
    pub message_id: Option<i64>,
    pub message_key: Option<String>,
    pub event_id: Option<i64>,
    pub event_occurrence_start: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    pub parent_id: Option<i64>,
    pub sort_order: i64,
    pub archived: bool,
    /// Open reminders in it.
    pub open: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    pub sort_order: i64,
}

/// Which reminders to list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReminderList {
    /// No project (C3.2).
    Inbox,
    /// Due on or before this day: overdue and today (C4.1 builds on it).
    Today(NaiveDate),
    /// A dated list with a day strip; start and end are in the viewing zone.
    Upcoming(NaiveDate, NaiveDate),
    SavedFilter(i64),
    Search(String),
    /// Completed occurrences are read from the history table, not the current item rows.
    Completed,
    Project(i64),
    Label(String),
    /// Due in `[start, end)`, for the calendar and the Day rail.
    Between(NaiveDate, NaiveDate),
    /// Everything not done, for export and search.
    All,
}

/// What completing did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Completion {
    /// It is done.
    Done,
    /// It repeats: this occurrence is logged and the reminder is now due then (C4.5).
    Moved(Due),
}

/// One completion, including the due date before advancing a recurrent item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReminderCompletion {
    pub id: i64,
    pub reminder_id: i64,
    pub title: String,
    pub notes: Option<String>,
    pub due: Option<Due>,
    pub scheduled: Option<NaiveDate>,
    pub occurrence: u32,
    pub completed_at: i64,
    pub final_occurrence: bool,
}

const COMPLETION_COLUMNS: &str = "id, reminder_id, title, notes, due_date, due_minute, due_tz,
    scheduled_date, occurrence_index, completed_at, final";

fn completion_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReminderCompletion> {
    Ok(ReminderCompletion {
        id: row.get(0)?,
        reminder_id: row.get(1)?,
        title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        notes: row.get(3)?,
        due: parse_date(row.get(4)?).map(|date| Due {
            date,
            minute: row.get(5).ok().flatten(),
            tz: row.get(6).ok().flatten(),
        }),
        scheduled: parse_date(row.get(7)?),
        occurrence: row.get(8)?,
        completed_at: row.get(9)?,
        final_occurrence: row.get(10)?,
    })
}

fn write_completion(conn: &Connection, entry: &ReminderCompletion) -> Result<()> {
    conn.execute(
        "INSERT INTO reminder_completion (id, reminder_id, title, notes, due_date, due_minute,
            due_tz, scheduled_date, occurrence_index, completed_at, final)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            entry.id,
            entry.reminder_id,
            entry.title,
            entry.notes,
            entry.due.as_ref().map(|due| date_text(due.date)),
            entry.due.as_ref().and_then(|due| due.minute),
            entry.due.as_ref().and_then(|due| due.tz.as_deref()),
            entry.scheduled.map(date_text),
            entry.occurrence,
            entry.completed_at,
            entry.final_occurrence
        ],
    )?;
    Ok(())
}

fn allocate_id(conn: &Connection, sequence: &str) -> Result<i64> {
    Ok(conn.query_row(
        "UPDATE meta SET value = CAST(value AS INTEGER) + 1
         WHERE key = ?1 RETURNING CAST(value AS INTEGER)",
        [sequence],
        |row| row.get(0),
    )?)
}

/// Exact reminder and recurrence history state before an undoable operation.
#[derive(Clone, Debug, Default)]
pub struct ReminderSnapshot {
    pub reminders: Vec<Reminder>,
    history: Vec<ReminderCompletion>,
}

fn snapshot(conn: &Connection, ids: &[i64]) -> Result<ReminderSnapshot> {
    let mut out = ReminderSnapshot::default();
    let mut queue = ids.to_vec();
    let mut seen = std::collections::HashSet::new();
    let mut item = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM reminder_item r WHERE r.id = ?1"
    ))?;
    let mut children = conn.prepare_cached("SELECT id FROM reminder_item WHERE parent_id = ?1")?;
    let mut history = conn.prepare_cached(&format!(
        "SELECT {COMPLETION_COLUMNS} FROM reminder_completion WHERE reminder_id = ?1 ORDER BY id"
    ))?;
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        if let Some(reminder) = item.query_row([id], reminder_row).optional()? {
            out.reminders.push(reminder);
            for entry in history.query_map([id], completion_row)? {
                out.history.push(entry?);
            }
            for child in children.query_map([id], |row| row.get(0))? {
                queue.push(child?);
            }
        }
    }
    out.reminders
        .sort_by_key(|item| (item.parent_id.is_some(), item.id));
    load_labels(conn, &mut out.reminders)?;
    Ok(out)
}

fn restore(tx: &Connection, snapshot: &ReminderSnapshot) -> Result<()> {
    for reminder in &snapshot.reminders {
        // A linked message/event may have been removed while the Undo bar was visible.
        let mut reminder = reminder.clone();
        for (table, linked) in [
            ("message", &mut reminder.message_id),
            ("event", &mut reminder.event_id),
        ] {
            if let Some(id) = *linked {
                let exists: bool = tx.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id = ?1)"),
                    [id],
                    |row| row.get(0),
                )?;
                if !exists {
                    *linked = None;
                }
            }
        }
        write_reminder(tx, &reminder)?;
        tx.execute(
            "DELETE FROM reminder_completion WHERE reminder_id = ?1",
            [reminder.id],
        )?;
    }
    for entry in &snapshot.history {
        write_completion(tx, entry)?;
    }
    Ok(())
}

fn complete(
    conn: &Connection,
    reminder: &Reminder,
    now: i64,
    today: NaiveDate,
) -> Result<Completion> {
    if reminder.is_done() {
        return Ok(Completion::Done);
    }
    let count = reminder.recurrence.index.saturating_add(1);
    let next = match (&reminder.repeat, &reminder.due) {
        (Some(repeat), Some(due)) => {
            let scheduled = reminder.recurrence.scheduled.unwrap_or(due.date);
            let anchor = reminder.recurrence.anchor.unwrap_or(scheduled);
            advance_repeat(repeat, anchor, scheduled, today, count)?
        }
        _ => None,
    };
    write_completion(
        conn,
        &ReminderCompletion {
            id: allocate_id(conn, "reminder_completion_last_id")?,
            reminder_id: reminder.id,
            title: reminder.title.clone(),
            notes: reminder.notes.clone(),
            due: reminder.due.clone(),
            scheduled: reminder.recurrence.scheduled,
            occurrence: reminder.recurrence.index,
            completed_at: now,
            final_occurrence: next.is_none(),
        },
    )?;
    if let Some(next) = next {
        let due = Due {
            date: next,
            minute: reminder.recurrence.minute,
            tz: reminder.recurrence.timezone.clone(),
        };
        conn.execute(
            "UPDATE reminder_item SET due_date = ?2, scheduled_date = ?2, occurrence_index = ?3,
             due_minute = ?4, due_tz = ?5 WHERE id = ?1",
            params![reminder.id, date_text(next), count, due.minute, due.tz],
        )?;
        return Ok(Completion::Moved(due));
    }
    conn.execute(
        "UPDATE reminder_item SET completed_at = ?2 WHERE id = ?1",
        params![reminder.id, now],
    )?;
    Ok(Completion::Done)
}

/// Structural changes such as project/section reordering and archive are also undoable.
#[derive(Clone, Debug)]
pub struct OrganizationSnapshot {
    projects: Vec<(i64, String, Option<String>, Option<i64>, i64, bool)>,
    sections: Vec<Section>,
    reminders: ReminderSnapshot,
}

fn ordered_ids(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(sql)?;
    Ok(statement
        .query_map(params, |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn insert_before(ids: &mut Vec<i64>, id: i64, before: Option<i64>) -> Result<()> {
    ids.retain(|other| *other != id);
    let at = match before {
        Some(before) => ids
            .iter()
            .position(|other| *other == before)
            .ok_or_else(|| anyhow::anyhow!("The destination is not in the same group."))?,
        None => ids.len(),
    };
    ids.insert(at, id);
    Ok(())
}

fn assign_order(conn: &Connection, sql: &str, ids: &[i64]) -> Result<()> {
    let mut update = conn.prepare(sql)?;
    for (index, id) in ids.iter().enumerate() {
        update.execute(params![id, index as i64 + 1])?;
    }
    Ok(())
}

const COLUMNS: &str = "r.id, r.title, r.notes, r.project_id, r.section_id, r.parent_id, \
     r.sort_order, r.priority, r.due_date, r.due_minute, r.due_tz, r.duration_minutes, \
     r.deadline, r.rrule, r.repeat_from_completion, r.alerts, r.collapsed, r.completed_at, \
     r.created_at, r.message_id, r.message_key, r.event_id, r.event_occurrence_start,
     r.repeat_anchor, r.scheduled_date, r.occurrence_index, r.absolute_alerts, r.mute_default_alert,
     r.repeat_minute, r.repeat_tz, r.sync_start_json";

fn parse_date(text: Option<String>) -> Option<NaiveDate> {
    text.and_then(|text| NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok())
}

fn date_text(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn reminder_row(row: &rusqlite::Row) -> rusqlite::Result<Reminder> {
    let due = parse_date(row.get(8)?).map(|date| Due {
        date,
        minute: row
            .get::<_, Option<i64>>(9)
            .ok()
            .flatten()
            .map(|m| m as u16),
        tz: row.get(10).ok().flatten(),
    });
    let repeat = row.get::<_, Option<String>>(13)?.map(|rrule| Repeat {
        rrule,
        from_completion: row.get::<_, i64>(14).unwrap_or(0) != 0,
    });
    let alerts = row
        .get::<_, Option<String>>(15)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    Ok(Reminder {
        id: row.get(0)?,
        title: row.get(1)?,
        notes: row.get(2)?,
        project_id: row.get(3)?,
        section_id: row.get(4)?,
        parent_id: row.get(5)?,
        sort_order: row.get(6)?,
        priority: row.get::<_, i64>(7)?.clamp(1, 4) as u8,
        due,
        start: row
            .get::<_, Option<String>>(30)?
            .and_then(|json| serde_json::from_str(&json).ok()),
        duration_minutes: row.get::<_, Option<i64>>(11)?.map(|m| m.max(0) as u32),
        deadline: parse_date(row.get(12)?),
        repeat,
        alerts,
        absolute_alerts: row
            .get::<_, Option<String>>(26)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default(),
        mute_default_alert: row.get(27)?,
        recurrence: RecurrencePosition {
            anchor: parse_date(row.get(23)?),
            scheduled: parse_date(row.get(24)?),
            index: row.get(25)?,
            minute: row.get(28)?,
            timezone: row.get(29)?,
        },
        collapsed: row.get::<_, i64>(16)? != 0,
        completed_at: row.get(17)?,
        created_at: row.get(18)?,
        message_id: row.get(19)?,
        message_key: row.get(20)?,
        event_id: row.get(21)?,
        event_occurrence_start: row.get(22)?,
        labels: Vec::new(),
    })
}

fn load_labels(conn: &Connection, reminders: &mut [Reminder]) -> Result<()> {
    let mut statement = conn
        .prepare_cached("SELECT label FROM reminder_label WHERE reminder_id = ?1 ORDER BY label")?;
    for reminder in reminders {
        reminder.labels = statement
            .query_map([reminder.id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
    }
    Ok(())
}

fn write_labels(conn: &Connection, id: i64, labels: &[String]) -> Result<()> {
    conn.execute("DELETE FROM reminder_label WHERE reminder_id = ?1", [id])?;
    let mut seen = std::collections::HashSet::new();
    for label in labels {
        let label = label.trim().trim_start_matches('@');
        if !label.is_empty() && seen.insert(label.to_lowercase()) {
            conn.execute(
                "INSERT OR IGNORE INTO reminder_label (reminder_id, label) VALUES (?1, ?2)",
                params![id, label],
            )?;
        }
    }
    Ok(())
}

/// Write every column of `reminder` to its row, inserting the row if it is gone (undo).
fn write_reminder(conn: &Connection, reminder: &Reminder) -> Result<()> {
    let due = reminder.due.as_ref();
    conn.execute(
        "INSERT INTO reminder_item (id, title, notes, project_id, section_id, parent_id,
             sort_order, priority, due_date, due_minute, due_tz, duration_minutes, deadline, rrule,
             repeat_from_completion, alerts, collapsed, completed_at, created_at, message_id,
             message_key, event_id, event_occurrence_start, repeat_anchor, scheduled_date, occurrence_index,
             absolute_alerts, mute_default_alert, repeat_minute, repeat_tz, sync_start_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31)
         ON CONFLICT(id) DO UPDATE SET title = excluded.title, notes = excluded.notes,
             project_id = excluded.project_id, section_id = excluded.section_id,
             parent_id = excluded.parent_id, sort_order = excluded.sort_order,
             priority = excluded.priority, due_date = excluded.due_date,
             due_minute = excluded.due_minute, due_tz = excluded.due_tz,
             duration_minutes = excluded.duration_minutes, deadline = excluded.deadline,
             rrule = excluded.rrule, repeat_from_completion = excluded.repeat_from_completion,
             alerts = excluded.alerts, collapsed = excluded.collapsed,
             completed_at = excluded.completed_at, message_id = excluded.message_id,
             message_key = excluded.message_key, event_id = excluded.event_id,
             event_occurrence_start = excluded.event_occurrence_start,
             repeat_anchor = excluded.repeat_anchor, scheduled_date = excluded.scheduled_date,
             occurrence_index = excluded.occurrence_index, absolute_alerts = excluded.absolute_alerts,
             mute_default_alert = excluded.mute_default_alert, repeat_minute = excluded.repeat_minute, repeat_tz = excluded.repeat_tz, sync_start_json=excluded.sync_start_json",
        params![
            reminder.id,
            reminder.title,
            reminder.notes,
            reminder.project_id,
            reminder.section_id,
            reminder.parent_id,
            reminder.sort_order,
            i64::from(reminder.priority.clamp(1, 4)),
            due.map(|due| date_text(due.date)),
            due.and_then(|due| due.minute).map(i64::from),
            due.and_then(|due| due.tz.clone()),
            reminder.duration_minutes.map(i64::from),
            reminder.deadline.map(date_text),
            reminder.repeat.as_ref().map(|repeat| repeat.rrule.clone()),
            reminder
                .repeat
                .as_ref()
                .is_some_and(|repeat| repeat.from_completion) as i64,
            (!reminder.alerts.is_empty())
                .then(|| serde_json::to_string(&reminder.alerts).unwrap_or_default()),
            reminder.collapsed as i64,
            reminder.completed_at,
            reminder.created_at,
            reminder.message_id,
            reminder.message_key,
            reminder.event_id,
            reminder.event_occurrence_start,
            reminder.recurrence.anchor.map(date_text),
            reminder.recurrence.scheduled.map(date_text),
            reminder.recurrence.index,
            (!reminder.absolute_alerts.is_empty()).then(|| serde_json::to_string(&reminder.absolute_alerts).unwrap_or_default()),
            reminder.mute_default_alert,
            reminder.recurrence.minute,
            reminder.recurrence.timezone,
            reminder.start.as_ref().map(serde_json::to_string).transpose()?,
        ],
    )?;
    write_labels(conn, reminder.id, &reminder.labels)
}

// Archived projects remain exportable, but their work stops appearing in daily lists.
const ACTIVE_PROJECT: &str = " AND NOT EXISTS (
    SELECT 1 FROM project p LEFT JOIN project parent ON parent.id = p.parent_id
    WHERE p.id = r.project_id AND (p.archived = 1 OR parent.archived = 1)
)";

fn list_filter(list: &ReminderList) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    match list {
        // Sub-reminders follow their parent's project, so the Inbox is every row whose top
        // reminder has no project.
        ReminderList::Inbox => ("r.project_id IS NULL".into(), Vec::new()),
        ReminderList::Today(today) => (
            "r.due_date IS NOT NULL AND r.due_date <= ?1".into(),
            vec![Value::Text(date_text(*today))],
        ),
        ReminderList::Project(id) => ("r.project_id = ?1".into(), vec![Value::Integer(*id)]),
        ReminderList::Label(label) => (
            "r.id IN (SELECT reminder_id FROM reminder_label WHERE label = ?1 COLLATE NOCASE)"
                .into(),
            vec![Value::Text(label.clone())],
        ),
        ReminderList::Between(start, end) | ReminderList::Upcoming(start, end) => (
            "r.due_date >= ?1 AND r.due_date < ?2".into(),
            vec![Value::Text(date_text(*start)), Value::Text(date_text(*end))],
        ),
        ReminderList::All => ("1".into(), Vec::new()),
        ReminderList::Search(text) => {
            let query = agenda::search_query(text);
            if query.is_empty() {
                ("0".into(), Vec::new())
            } else {
                ("r.id IN (SELECT rowid FROM reminder_item_fts WHERE reminder_item_fts MATCH ?1)".into(),
                 vec![Value::Text(query)])
            }
        }
        // These lists are materialized with a viewing date or from a different table.
        ReminderList::SavedFilter(_) | ReminderList::Completed => ("0".into(), Vec::new()),
    }
}

fn insert_reminder_at(tx: &Connection, new: &NewReminder, now: i64) -> Result<i64> {
    if new.title.trim().is_empty() {
        bail!("a reminder needs a title");
    }
    let sort_order: i64 = tx.query_row(
        "SELECT coalesce(max(sort_order), 0) + 1 FROM reminder_item",
        [],
        |row| row.get(0),
    )?;
    let (parent_id, project_id, section_id) = if let Some(parent) = new.parent_id {
        let (parent, project, section) = tx.query_row(
                    "SELECT coalesce(parent_id, id), project_id, section_id FROM reminder_item WHERE id = ?1",
                    [parent], |row| Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?)),
                )?;
        (Some(parent), project, section)
    } else {
        (None, new.project_id, new.section_id)
    };
    let id = tx.query_row(
        "UPDATE meta SET value = CAST(value AS INTEGER) + 1
                 WHERE key = 'reminder_last_id' RETURNING CAST(value AS INTEGER)",
        [],
        |row| row.get(0),
    )?;
    write_reminder(
        tx,
        &Reminder {
            id,
            title: new.title.trim().into(),
            notes: new.notes.clone(),
            project_id,
            section_id,
            parent_id,
            sort_order,
            priority: new.priority.unwrap_or(PRIORITY_NONE),
            due: new.due.clone(),
            start: new.start.clone(),
            duration_minutes: new.duration_minutes,
            deadline: new.deadline,
            repeat: new.repeat.clone(),
            alerts: new.alerts.clone(),
            absolute_alerts: new.absolute_alerts.clone(),
            mute_default_alert: new.mute_default_alert,
            recurrence: RecurrencePosition::starting(new.repeat.as_ref().and(new.due.as_ref())),
            collapsed: false,
            completed_at: None,
            created_at: now,
            message_id: new.message_id,
            message_key: new.message_key.clone(),
            event_id: new.event_id,
            event_occurrence_start: new.event_occurrence_start,
            labels: new.labels.clone(),
        },
    )?;
    Ok(id)
}

impl Store {
    pub fn insert_reminder(&self, new: &NewReminder, now: i64) -> Result<i64> {
        self.transaction(|tx| insert_reminder_at(tx, new, now))
    }

    pub fn reminder(&self, id: i64) -> Result<Option<Reminder>> {
        self.with_db(|conn| {
            let reminder = conn
                .query_row(
                    &format!("SELECT {COLUMNS} FROM reminder_item r WHERE r.id = ?1"),
                    [id],
                    reminder_row,
                )
                .optional()?;
            Ok(match reminder {
                Some(reminder) => {
                    let mut one = [reminder];
                    load_labels(conn, &mut one)?;
                    let [reminder] = one;
                    Some(reminder)
                }
                None => None,
            })
        })
    }

    /// The reminders in a list, in their order. Done ones only when asked.
    pub fn reminders(&self, list: &ReminderList, include_done: bool) -> Result<Vec<Reminder>> {
        let (filter, values) = list_filter(list);
        let active = if matches!(list, ReminderList::All) {
            ""
        } else {
            ACTIVE_PROJECT
        };
        let done = if include_done {
            ""
        } else {
            " AND r.completed_at IS NULL"
        };
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM reminder_item r WHERE {filter}{done}{active}
                 ORDER BY r.completed_at IS NOT NULL, r.sort_order, r.id"
            ))?;
            let mut rows = statement
                .query_map(rusqlite::params_from_iter(values), reminder_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            load_labels(conn, &mut rows)?;
            Ok(rows)
        })
    }

    /// Open reminders in the Inbox, and due today or earlier, for the sidebar.
    pub fn reminder_counts(&self, today: NaiveDate) -> Result<(i64, i64)> {
        self.with_db(|conn| {
            Ok(conn.query_row(
                &format!("SELECT
                     (SELECT count(*) FROM reminder_item
                      WHERE project_id IS NULL AND completed_at IS NULL),
                     (SELECT count(*) FROM reminder_item r
                      WHERE due_date IS NOT NULL AND due_date <= ?1 AND completed_at IS NULL{ACTIVE_PROJECT})"),
                [date_text(today)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
    }

    /// Save every field of an edited reminder.
    pub fn update_reminder(&self, reminder: &Reminder) -> Result<()> {
        self.transaction(|tx| {
            let before = tx.query_row(
                &format!("SELECT {COLUMNS} FROM reminder_item r WHERE r.id = ?1"),
                [reminder.id],
                reminder_row,
            )?;
            let mut reminder = reminder.clone();
            if reminder.repeat != before.repeat
                || (reminder.repeat.is_some() && reminder.recurrence.anchor.is_none())
            {
                reminder.recurrence = RecurrencePosition::starting(
                    reminder.repeat.as_ref().and(reminder.due.as_ref()),
                );
            } else if reminder.repeat.is_some()
                && reminder.due.as_ref().map(|due| (due.minute, &due.tz))
                    != before.due.as_ref().map(|due| (due.minute, &due.tz))
            {
                reminder.recurrence.minute = reminder.due.as_ref().and_then(|due| due.minute);
                reminder.recurrence.timezone = reminder.due.as_ref().and_then(|due| due.tz.clone());
            }
            write_reminder(tx, &reminder)?;
            // Children follow a parent into another project or section.
            tx.execute(
                "UPDATE reminder_item SET project_id = ?2, section_id = ?3 WHERE parent_id = ?1",
                params![reminder.id, reminder.project_id, reminder.section_id],
            )?;
            Ok(())
        })
    }

    /// A reminder and its children as they are now, including recurrence history (C3.11).
    pub fn reminder_snapshot(&self, ids: &[i64]) -> Result<ReminderSnapshot> {
        self.with_db(|conn| snapshot(conn, ids))
    }

    /// Put reminders and their history back exactly as they were before a change.
    pub fn restore_reminders(&self, snapshot: &ReminderSnapshot) -> Result<()> {
        self.transaction(|tx| restore(tx, snapshot))
    }

    /// Delete reminders and their sub-reminders.
    pub fn delete_reminders(&self, ids: &[i64]) -> Result<()> {
        self.transaction(|tx| {
            for id in ids {
                tx.execute("DELETE FROM reminder_item WHERE id = ?1", [id])?;
            }
            Ok(())
        })
    }

    /// Complete one reminder or, after confirmation, all of its open children atomically.
    pub fn complete_reminder_group(
        &self,
        id: i64,
        with_children: bool,
        now: i64,
        today: NaiveDate,
    ) -> Result<(ReminderSnapshot, Completion)> {
        self.transaction(|tx| {
            let before = snapshot(tx, &[id])?;
            let Some(parent) = before.reminders.iter().find(|item| item.id == id) else {
                bail!("reminder {id} is gone");
            };
            if with_children {
                for child in before
                    .reminders
                    .iter()
                    .filter(|item| item.id != id && !item.is_done())
                {
                    complete(tx, child, now, today)?;
                }
            }
            let outcome = complete(tx, parent, now, today)?;
            Ok((before, outcome))
        })
    }

    pub fn complete_reminder(&self, id: i64, now: i64, today: NaiveDate) -> Result<Completion> {
        self.complete_reminder_group(id, false, now, today)
            .map(|(_, outcome)| outcome)
    }

    pub fn uncomplete_reminder(&self, id: i64) -> Result<()> {
        self.transaction(|conn| {
            conn.execute("DELETE FROM reminder_completion WHERE id = (
                SELECT id FROM reminder_completion WHERE reminder_id = ?1 AND final = 1 ORDER BY id DESC LIMIT 1
            ) AND (SELECT completed_at FROM reminder_item WHERE id = ?1) IS NOT NULL", [id])?;
            conn.execute("UPDATE reminder_item SET completed_at = NULL WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    /// Indent under the reminder above (`Some`) or outdent to the top (`None`) (C3.5). One level
    /// of nesting under a parent keeps lists readable; deeper indents attach to the top parent.
    pub fn set_reminder_parent(&self, id: i64, parent: Option<i64>) -> Result<()> {
        self.transaction(|tx| {
            let parent = match parent {
                Some(parent) if parent != id => {
                    let grand: Option<i64> = tx.query_row(
                        "SELECT parent_id FROM reminder_item WHERE id = ?1",
                        [parent],
                        |row| row.get(0),
                    )?;
                    Some(grand.unwrap_or(parent))
                }
                _ => None,
            };
            match parent {
                Some(parent) if parent != id => {
                    let (project, section): (Option<i64>, Option<i64>) = tx.query_row(
                        "SELECT project_id, section_id FROM reminder_item WHERE id = ?1",
                        [parent],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    tx.execute(
                        "UPDATE reminder_item SET parent_id = ?2, project_id = ?3, section_id = ?4
                         WHERE id = ?1",
                        params![id, parent, project, section],
                    )?;
                    // Its own children move up to the new parent: one level only.
                    tx.execute(
                        "UPDATE reminder_item SET parent_id = ?2, project_id = ?3, section_id = ?4
                         WHERE parent_id = ?1",
                        params![id, parent, project, section],
                    )?;
                }
                _ => {
                    tx.execute(
                        "UPDATE reminder_item SET parent_id = NULL WHERE id = ?1",
                        [id],
                    )?;
                }
            }
            Ok(())
        })
    }

    /// Drag a reminder to a sibling, or append it to a project/section or the Inbox. An entire
    /// branch stays together, and moving into a group does not silently turn it into a sub-reminder.
    pub fn place_reminder(
        &self,
        id: i64,
        group: Option<(Option<i64>, Option<i64>)>,
        before: Option<i64>,
    ) -> Result<ReminderSnapshot> {
        self.transaction(|tx| {
            let (project, section, parent, done): (Option<i64>, Option<i64>, Option<i64>, bool) = tx.query_row(
                "SELECT project_id, section_id, parent_id, completed_at IS NOT NULL FROM reminder_item WHERE id = ?1",
                [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            if before == Some(id) {
                return snapshot(tx, &[id]);
            }
            let (project, section, parent) = if let Some((to_project, to_section)) = group {
                (to_project, to_section, None)
            } else if let Some(before) = before {
                let (to_project, to_section, to_parent, target_done): (Option<i64>, Option<i64>, Option<i64>, bool) =
                    tx.query_row("SELECT project_id, section_id, parent_id, completed_at IS NOT NULL FROM reminder_item WHERE id = ?1",
                        [before], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
                if to_parent != parent || target_done != done {
                    bail!("Drop beside a reminder at the same level, or onto a section or project.");
                }
                (to_project, to_section, to_parent)
            } else {
                (project, section, parent)
            };
            if let Some(section) = section {
                let owner: i64 = tx.query_row("SELECT project_id FROM section WHERE id = ?1", [section], |row| row.get(0))?;
                if project != Some(owner) { bail!("That section is in another project."); }
            }
            let mut order = ordered_ids(tx,
                "SELECT id FROM reminder_item WHERE project_id IS ?1 AND section_id IS ?2 AND parent_id IS ?3
                 AND (completed_at IS NOT NULL) = ?4 ORDER BY sort_order, id",
                params![project, section, parent, done])?;
            let mut affected = order.clone();
            affected.push(id);
            let snapshot = snapshot(tx, &affected)?;
            insert_before(&mut order, id, before)?;
            tx.execute("UPDATE reminder_item SET project_id = ?2, section_id = ?3, parent_id = ?4 WHERE id = ?1",
                params![id, project, section, parent])?;
            tx.execute("UPDATE reminder_item SET project_id = ?2, section_id = ?3 WHERE parent_id = ?1",
                params![id, project, section])?;
            assign_order(tx, "UPDATE reminder_item SET sort_order = ?2 WHERE id = ?1", &order)?;
            Ok(snapshot)
        })
    }

    /// Swap a reminder's place with the one before (`-1`) or after (`1`) among `order`, the ids
    /// as the list shows them (C3.4). Returns whether it moved.
    pub fn move_reminder(&self, id: i64, order: &[i64], direction: i32) -> Result<bool> {
        let Some(index) = order.iter().position(|other| *other == id) else {
            return Ok(false);
        };
        let target = index as i64 + i64::from(direction.signum());
        if target < 0 || target as usize >= order.len() {
            return Ok(false);
        }
        let other = order[target as usize];
        self.transaction(|tx| {
            let order_of = |id: i64| -> rusqlite::Result<i64> {
                tx.query_row(
                    "SELECT sort_order FROM reminder_item WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
            };
            let (mine, theirs) = (order_of(id)?, order_of(other)?);
            let (mine, theirs) = if mine == theirs {
                (theirs + i64::from(direction.signum()), mine)
            } else {
                (theirs, mine)
            };
            tx.execute(
                "UPDATE reminder_item SET sort_order = ?2 WHERE id = ?1",
                params![id, mine],
            )?;
            tx.execute(
                "UPDATE reminder_item SET sort_order = ?2 WHERE id = ?1",
                params![other, theirs],
            )?;
            Ok(true)
        })
    }

    pub fn set_reminder_collapsed(&self, id: i64, collapsed: bool) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE reminder_item SET collapsed = ?2 WHERE id = ?1",
                params![id, collapsed as i64],
            )?;
            Ok(())
        })
    }

    /// A message's subject and Message-ID, to make a reminder from it (C3.9).
    pub fn message_for_reminder(&self, id: i64) -> Result<Option<(String, Option<String>)>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT coalesce(subject, ''), message_id FROM message WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    /// Reminders made from a message (C3.9).
    pub fn reminders_for_message(&self, message_id: i64) -> Result<Vec<Reminder>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM reminder_item r WHERE r.message_id = ?1 ORDER BY r.id"
            ))?;
            let mut rows = statement
                .query_map([message_id], reminder_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            load_labels(conn, &mut rows)?;
            Ok(rows)
        })
    }

    /// The message a reminder links to: its row if it is still there, else whichever message
    /// carries its Message-ID now.
    pub fn reminder_message(&self, reminder: &Reminder) -> Result<Option<i64>> {
        self.with_db(|conn| {
            if let Some(id) = reminder.message_id {
                let exists: Option<i64> = conn
                    .query_row("SELECT id FROM message WHERE id = ?1", [id], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if exists.is_some() {
                    return Ok(exists);
                }
            }
            let Some(key) = &reminder.message_key else {
                return Ok(None);
            };
            Ok(conn
                .query_row(
                    "SELECT id FROM message WHERE message_id = ?1 ORDER BY id LIMIT 1",
                    [key],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    // Projects and sections (C3.4).

    pub fn projects(&self, include_archived: bool) -> Result<Vec<Project>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT p.id, p.name, p.color, p.parent_id, p.sort_order, (p.archived = 1 OR coalesce(parent.archived, 0) = 1),
                        (SELECT count(*) FROM reminder_item r
                         WHERE r.project_id = p.id AND r.completed_at IS NULL)
                 FROM project p LEFT JOIN project parent ON parent.id = p.parent_id
                 WHERE ?1 OR (p.archived = 0 AND coalesce(parent.archived, 0) = 0)
                 ORDER BY coalesce((SELECT sort_order FROM project q WHERE q.id = p.parent_id),
                                   p.sort_order),
                          p.parent_id IS NOT NULL, p.sort_order, p.id",
            )?;
            Ok(statement
                .query_map([include_archived], |row| {
                    Ok(Project {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        color: row.get(2)?,
                        parent_id: row.get(3)?,
                        sort_order: row.get(4)?,
                        archived: row.get::<_, i64>(5)? != 0,
                        open: row.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A new project. Nesting is one level: a child of a child hangs off the top parent.
    pub fn insert_project(
        &self,
        name: &str,
        color: Option<&str>,
        parent: Option<i64>,
        now: i64,
    ) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            bail!("a project needs a name");
        }
        self.transaction(|tx| {
            let parent = match parent {
                Some(parent) => tx
                    .query_row(
                        "SELECT coalesce(parent_id, id) FROM project WHERE id = ?1",
                        [parent],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?,
                None => None,
            };
            let sort_order: i64 = tx.query_row(
                "SELECT coalesce(max(sort_order), 0) + 1 FROM project",
                [],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO project (name, color, parent_id, sort_order, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, color, parent, sort_order, now],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }

    /// The open project with this name, ignoring case: what `#Work` in quick add means.
    pub fn project_named(&self, name: &str) -> Result<Option<i64>> {
        self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id FROM project WHERE archived = 0
                     AND (name = ?1 COLLATE NOCASE OR replace(name, ' ', '') = ?1 COLLATE NOCASE)
                     ORDER BY id LIMIT 1",
                    [name],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn rename_project(&self, id: i64, name: &str, color: Option<&str>) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE project SET name = ?2, color = ?3 WHERE id = ?1",
                params![id, name.trim(), color],
            )?;
            Ok(())
        })
    }

    /// Update project details, including one level of nesting.
    pub fn update_project(
        &self,
        id: i64,
        name: &str,
        color: Option<&str>,
        parent: Option<i64>,
    ) -> Result<()> {
        if name.trim().is_empty() {
            bail!("A project needs a name.");
        }
        self.transaction(|tx| {
            if let Some(parent) = parent {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM project WHERE id = ?1 AND parent_id IS NULL AND archived = 0)
                       AND NOT EXISTS(SELECT 1 FROM project WHERE parent_id = ?2)",
                    params![parent, id], |row| row.get(0))?;
                if !valid || parent == id { bail!("Projects can only nest one level."); }
            }
            tx.execute("UPDATE project SET name = ?2, color = ?3, parent_id = ?4 WHERE id = ?1",
                params![id, name.trim(), color, parent])?;
            Ok(())
        })
    }

    pub fn place_project_before(&self, id: i64, target: i64) -> Result<()> {
        if id == target {
            return Ok(());
        }
        self.transaction(|tx| {
            let parent: Option<i64> = tx.query_row("SELECT parent_id FROM project WHERE id = ?1 AND archived = 0",
                [id], |row| row.get(0))?;
            let mut order = ordered_ids(tx, "SELECT id FROM project WHERE parent_id IS ?1 AND archived = 0 ORDER BY sort_order, id", [parent])?;
            insert_before(&mut order, id, Some(target))?;
            assign_order(tx, "UPDATE project SET sort_order = ?2 WHERE id = ?1", &order)
        })
    }

    pub fn move_section(&self, id: i64, before: Option<i64>, direction: i32) -> Result<()> {
        if before == Some(id) {
            return Ok(());
        }
        self.transaction(|tx| {
            let project: i64 = tx.query_row(
                "SELECT project_id FROM section WHERE id = ?1",
                [id],
                |row| row.get(0),
            )?;
            let mut order = ordered_ids(
                tx,
                "SELECT id FROM section WHERE project_id = ?1 ORDER BY sort_order, id",
                [project],
            )?;
            if before.is_some() {
                insert_before(&mut order, id, before)?;
            } else if let Some(from) = order.iter().position(|other| *other == id) {
                if let Some(to) = from
                    .checked_add_signed(direction.signum() as isize)
                    .filter(|to| *to < order.len())
                {
                    order.swap(from, to);
                }
            }
            assign_order(
                tx,
                "UPDATE section SET sort_order = ?2 WHERE id = ?1",
                &order,
            )
        })
    }

    pub fn organization_snapshot(
        &self,
        removed_section: Option<i64>,
    ) -> Result<OrganizationSnapshot> {
        self.with_db(|conn| {
            let mut projects = conn
                .prepare("SELECT id, name, color, parent_id, sort_order, archived FROM project")?;
            let projects = projects
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut sections =
                conn.prepare("SELECT id, project_id, name, sort_order FROM section")?;
            let sections = sections
                .query_map([], |row| {
                    Ok(Section {
                        id: row.get(0)?,
                        project_id: row.get(1)?,
                        name: row.get(2)?,
                        sort_order: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let reminders = if let Some(id) = removed_section {
                snapshot(
                    conn,
                    &ordered_ids(
                        conn,
                        "SELECT id FROM reminder_item WHERE section_id = ?1",
                        [id],
                    )?,
                )?
            } else {
                ReminderSnapshot::default()
            };
            Ok(OrganizationSnapshot {
                projects,
                sections,
                reminders,
            })
        })
    }

    pub fn restore_organization(&self, before: &OrganizationSnapshot) -> Result<()> {
        self.transaction(|tx| {
            for (id, name, color, parent, order, archived) in &before.projects {
                tx.execute("UPDATE project SET name = ?2, color = ?3, parent_id = ?4, sort_order = ?5, archived = ?6 WHERE id = ?1",
                    params![id, name, color, parent, order, archived])?;
            }
            for section in &before.sections {
                tx.execute("INSERT INTO section (id, project_id, name, sort_order) VALUES (?1, ?2, ?3, ?4)
                    ON CONFLICT(id) DO UPDATE SET project_id = excluded.project_id, name = excluded.name, sort_order = excluded.sort_order",
                    params![section.id, section.project_id, section.name, section.sort_order])?;
            }
            restore(tx, &before.reminders)
        })
    }

    /// Archive keeps a project and its reminders out of the way without deleting them.
    pub fn set_project_archived(&self, id: i64, archived: bool) -> Result<()> {
        self.with_db(|conn| {
            // A child's own archive status remains independent. Restoring a child while its
            // parent stays archived makes the child a visible top-level project.
            conn.execute(
                "UPDATE project SET archived = ?2, parent_id = CASE WHEN ?2 = 0
                     AND EXISTS (SELECT 1 FROM project p WHERE p.id = project.parent_id AND p.archived = 1)
                     THEN NULL ELSE parent_id END
                 WHERE id = ?1",
                params![id, archived],
            )?;
            Ok(())
        })
    }

    /// Swap a project with its neighbour among the same parent's projects.
    pub fn move_project(&self, id: i64, direction: i32) -> Result<bool> {
        let projects = self.projects(false)?;
        let Some(project) = projects.iter().find(|project| project.id == id) else {
            return Ok(false);
        };
        let siblings: Vec<&Project> = projects
            .iter()
            .filter(|other| other.parent_id == project.parent_id)
            .collect();
        let index = siblings
            .iter()
            .position(|other| other.id == id)
            .unwrap_or(0) as i64;
        let target = index + i64::from(direction.signum());
        if target < 0 || target as usize >= siblings.len() {
            return Ok(false);
        }
        let other = siblings[target as usize];
        self.transaction(|tx| {
            tx.execute(
                "UPDATE project SET sort_order = ?2 WHERE id = ?1",
                params![project.id, other.sort_order],
            )?;
            tx.execute(
                "UPDATE project SET sort_order = ?2 WHERE id = ?1",
                params![other.id, project.sort_order],
            )?;
            Ok(true)
        })
    }

    pub fn sections(&self, project_id: i64) -> Result<Vec<Section>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, project_id, name, sort_order FROM section WHERE project_id = ?1
                 ORDER BY sort_order, id",
            )?;
            Ok(statement
                .query_map([project_id], |row| {
                    Ok(Section {
                        id: row.get(0)?,
                        project_id: row.get(1)?,
                        name: row.get(2)?,
                        sort_order: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn insert_section(&self, project_id: i64, name: &str) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            bail!("a section needs a name");
        }
        self.transaction(|conn| {
            let sort_order: i64 = conn.query_row(
                "SELECT coalesce(max(sort_order), 0) + 1 FROM section WHERE project_id = ?1",
                [project_id],
                |row| row.get(0),
            )?;
            let id = conn.query_row(
                "UPDATE meta SET value = CAST(value AS INTEGER) + 1
                 WHERE key = 'reminder_section_last_id' RETURNING CAST(value AS INTEGER)",
                [],
                |row| row.get::<_, i64>(0),
            )?;
            conn.execute(
                "INSERT INTO section (id, project_id, name, sort_order) VALUES (?1, ?2, ?3, ?4)",
                params![id, project_id, name, sort_order],
            )?;
            Ok(id)
        })
    }

    /// Delete a section; its reminders stay in the project, outside any section.
    pub fn delete_section(&self, id: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute("DELETE FROM section WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    /// Every label in use, with its open reminders.
    /// Done and total sub-reminders per parent, for a parent's "2/5" (C3.5).
    pub fn reminder_progress(&self) -> Result<std::collections::HashMap<i64, (u32, u32)>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare_cached(
                "SELECT parent_id, count(completed_at), count(*) FROM reminder_item
                 WHERE parent_id IS NOT NULL GROUP BY parent_id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, (row.get(1)?, row.get(2)?)))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn reminder_labels(&self) -> Result<Vec<(String, i64)>> {
        self.with_db(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT l.label, count(*) FROM reminder_label l
                 JOIN reminder_item r ON r.id = l.reminder_id
                 WHERE r.completed_at IS NULL{ACTIVE_PROJECT}
                 GROUP BY l.label COLLATE NOCASE ORDER BY l.label COLLATE NOCASE"
            ))?;
            Ok(statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;

    fn temp_store(name: &str) -> (Store, std::path::PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "snail-reminders-{name}-{}-{nonce}",
            std::process::id()
        ));
        let paths = Paths {
            config: root.join("config"),
            cache: root.join("cache"),
            log: root.join("log"),
        };
        (Store::open(&paths).unwrap(), root)
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn all_reminder_fields_persist_without_an_account() {
        let (store, root) = temp_store("fields");
        let d = date(2026, 12, 4);
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Call the bank".into(),
                    notes: Some("First line\nhttps://example.com".into()),
                    due: Some(Due {
                        date: d,
                        minute: Some(660),
                        tz: Some("America/Chicago".into()),
                    }),
                    duration_minutes: Some(30),
                    deadline: d.succ_opt(),
                    priority: Some(2),
                    labels: vec!["Admin".into(), "Phone".into(), "admin".into()],
                    repeat: Some(Repeat {
                        rrule: "FREQ=DAILY;INTERVAL=3".into(),
                        from_completion: true,
                    }),
                    alerts: vec![0, 30],
                    ..Default::default()
                },
                70,
            )
            .unwrap();
        let item = store.reminder(id).unwrap().unwrap();
        assert!(store.accounts().unwrap().is_empty());
        assert_eq!(item.created_at, 70);
        assert_eq!(
            item.notes.as_deref(),
            Some("First line\nhttps://example.com")
        );
        assert_eq!(item.priority, 2);
        assert_eq!(item.labels, ["Admin", "Phone"]);
        assert_eq!(
            item.due.as_ref().unwrap().tz.as_deref(),
            Some("America/Chicago")
        );
        assert_eq!(item.due.as_ref().unwrap().minute, Some(660));
        assert_eq!(item.duration_minutes, Some(30));
        assert_eq!(item.deadline, d.succ_opt());
        assert!(item.repeat.unwrap().from_completion);
        assert_eq!(item.alerts, [0, 30]);
        assert_eq!(store.reminder_counts(d).unwrap(), (1, 1));
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn moving_a_branch_across_projects_and_undo_preserves_sections_and_order() {
        let store = Store::open_in_memory().unwrap();
        let work = store.insert_project("Work", Some("2"), None, 0).unwrap();
        let tasks = store.insert_section(work, "Tasks").unwrap();
        let later = store.insert_section(work, "Later").unwrap();
        let parent = store
            .insert_reminder(
                &NewReminder {
                    title: "Parent".into(),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let child = store
            .insert_reminder(
                &NewReminder {
                    title: "Child".into(),
                    parent_id: Some(parent),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let before = store
            .place_reminder(parent, Some((Some(work), Some(tasks))), None)
            .unwrap();
        let moved = store
            .reminders(&ReminderList::Project(work), false)
            .unwrap();
        assert_eq!(moved.len(), 2);
        assert!(moved.iter().all(|r| r.section_id == Some(tasks)));
        assert_eq!(moved[1].parent_id, Some(parent));
        store.restore_reminders(&before).unwrap();
        assert_eq!(
            store.reminders(&ReminderList::Inbox, false).unwrap().len(),
            2
        );
        let before = store.organization_snapshot(None).unwrap();
        store.move_section(later, Some(tasks), 0).unwrap();
        assert_eq!(
            store
                .sections(work)
                .unwrap()
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            [later, tasks]
        );
        store.restore_organization(&before).unwrap();
        assert_eq!(
            store
                .sections(work)
                .unwrap()
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            [tasks, later]
        );
        assert_eq!(store.reminder(child).unwrap().unwrap().project_id, None);
    }

    #[test]
    fn deleting_and_undoing_a_group_does_not_collide_with_a_new_id_or_lose_history() {
        let store = Store::open_in_memory().unwrap();
        let d = date(2026, 12, 4);
        let parent = store
            .insert_reminder(
                &NewReminder {
                    title: "Parent".into(),
                    due: Some(Due::on(d)),
                    repeat: Some(Repeat {
                        rrule: "FREQ=DAILY".into(),
                        from_completion: false,
                    }),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let child = store
            .insert_reminder(
                &NewReminder {
                    title: "Child".into(),
                    parent_id: Some(parent),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let (before_completion, outcome) =
            store.complete_reminder_group(parent, true, 20, d).unwrap();
        assert!(matches!(outcome, Completion::Moved(_)));
        assert!(store.reminder(child).unwrap().unwrap().is_done());
        let before_delete = store.reminder_snapshot(&[parent]).unwrap();
        assert_eq!(before_delete.history.len(), 2);
        store.delete_reminders(&[parent]).unwrap();
        let later = store
            .insert_reminder(
                &NewReminder {
                    title: "Later".into(),
                    ..Default::default()
                },
                21,
            )
            .unwrap();
        assert!(later > child);
        store.restore_reminders(&before_delete).unwrap();
        assert_eq!(
            store.reminder_snapshot(&[parent]).unwrap().history,
            before_delete.history
        );
        assert_eq!(store.reminder(later).unwrap().unwrap().title, "Later");
        store.restore_reminders(&before_completion).unwrap();
        assert!(
            store
                .reminder_snapshot(&[parent])
                .unwrap()
                .history
                .is_empty()
        );
        assert!(!store.reminder(child).unwrap().unwrap().is_done());
        assert_eq!(
            store.reminder(parent).unwrap().unwrap().due,
            Some(Due::on(d))
        );
    }

    #[test]
    fn nesting_archiving_and_restoring_do_not_lose_project_reminders() {
        let store = Store::open_in_memory().unwrap();
        let home = store.insert_project("Home", Some("1"), None, 0).unwrap();
        let other = store.insert_project("Other", Some("0"), None, 0).unwrap();
        let repairs = store.insert_project("Repairs", Some("2"), None, 0).unwrap();
        store.place_project_before(other, home).unwrap();
        store
            .update_project(repairs, "Repairs", Some("4"), Some(home))
            .unwrap();
        assert!(
            store
                .update_project(home, "Home", None, Some(repairs))
                .is_err()
        );
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Boiler".into(),
                    project_id: Some(repairs),
                    due: Some(Due::on(date(2026, 12, 4))),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let before = store.organization_snapshot(None).unwrap();
        store.set_project_archived(home, true).unwrap();
        assert_eq!(store.projects(false).unwrap()[0].id, other);
        assert_eq!(store.reminder_counts(date(2026, 12, 4)).unwrap(), (0, 0));
        assert_eq!(
            store.reminder(id).unwrap().unwrap().project_id,
            Some(repairs)
        );
        store.restore_organization(&before).unwrap();
        let projects = store.projects(false).unwrap();
        assert_eq!(
            projects.iter().map(|p| p.id).collect::<Vec<_>>(),
            [other, home, repairs]
        );
        assert_eq!(projects[2].color.as_deref(), Some("4"));
        assert_eq!(store.reminder_counts(date(2026, 12, 4)).unwrap(), (0, 1));
    }

    #[test]
    fn a_reminder_still_resolves_an_archived_and_rebuilt_message() {
        use crate::store::NewMessage;
        use crate::triage::TriageAction;
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let inbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
        let message = NewMessage {
            account_id: account,
            mailbox_id: Some(inbox),
            subject: Some("Friday lunch".into()),
            message_id: Some("<lunch@example.com>".into()),
            ..Default::default()
        };
        let row = store.insert_message(&message).unwrap();
        let (title, key) = store.message_for_reminder(row).unwrap().unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title,
                    message_id: Some(row),
                    message_key: key,
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        store
            .apply_triage(row, &TriageAction::Archive, "archive:reminder", 1)
            .unwrap();
        assert_ne!(store.message_mailbox(row).unwrap(), Some(inbox));
        assert_eq!(
            store
                .reminder_message(&store.reminder(id).unwrap().unwrap())
                .unwrap(),
            Some(row)
        );
        store.delete_message(row).unwrap();
        let rebuilt = store.insert_message(&message).unwrap();
        let item = store.reminder(id).unwrap().unwrap();
        assert_eq!(item.message_id, None);
        assert_eq!(store.reminder_message(&item).unwrap(), Some(rebuilt));
    }

    #[test]
    fn reminders_land_in_the_inbox_and_in_projects_with_labels() {
        let (store, root) = temp_store("lists");
        let work = store
            .insert_project("Work", Some("#cc3333"), None, 1)
            .unwrap();
        let inbox = store
            .insert_reminder(
                &NewReminder {
                    title: "Call the bank".into(),
                    due: Some(Due::at(date(2026, 12, 4), 10 * 60)),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        let report = store
            .insert_reminder(
                &NewReminder {
                    title: "Expense report".into(),
                    project_id: Some(work),
                    priority: Some(2),
                    labels: vec!["@admin".into(), "deep".into()],
                    duration_minutes: Some(30),
                    deadline: Some(date(2026, 12, 10)),
                    ..Default::default()
                },
                2,
            )
            .unwrap();
        let inbox_rows = store.reminders(&ReminderList::Inbox, false).unwrap();
        assert_eq!(
            inbox_rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![inbox]
        );
        let work_rows = store
            .reminders(&ReminderList::Project(work), false)
            .unwrap();
        assert_eq!(work_rows[0].id, report);
        assert_eq!(work_rows[0].labels, vec!["admin", "deep"]);
        assert_eq!(work_rows[0].priority, 2);
        assert_eq!(
            store
                .reminders(&ReminderList::Label("ADMIN".into()), false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(store.reminder_counts(date(2026, 12, 4)).unwrap(), (1, 1));
        assert_eq!(store.project_named("work").unwrap(), Some(work));
        assert_eq!(store.projects(false).unwrap()[0].open, 1);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sub_reminders_follow_their_parent_and_undo_restores_a_delete() {
        let (store, root) = temp_store("children");
        let home = store.insert_project("Home", None, None, 1).unwrap();
        let rent = store
            .insert_reminder(
                &NewReminder {
                    title: "Pay rent".into(),
                    project_id: Some(home),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        let transfer = store
            .insert_reminder(
                &NewReminder {
                    title: "Transfer from savings".into(),
                    ..Default::default()
                },
                2,
            )
            .unwrap();
        // Indent: it joins the parent's project.
        store.set_reminder_parent(transfer, Some(rent)).unwrap();
        let child = store.reminder(transfer).unwrap().unwrap();
        assert_eq!(
            (child.parent_id, child.project_id),
            (Some(rent), Some(home))
        );

        let snapshot = store.reminder_snapshot(&[rent]).unwrap();
        assert_eq!(snapshot.reminders.len(), 2);
        store.delete_reminders(&[rent]).unwrap();
        assert!(
            store.reminder(transfer).unwrap().is_none(),
            "children go too"
        );
        store.restore_reminders(&snapshot).unwrap();
        assert_eq!(store.reminder(transfer).unwrap().unwrap(), child);

        // Outdent.
        store.set_reminder_parent(transfer, None).unwrap();
        assert_eq!(store.reminder(transfer).unwrap().unwrap().parent_id, None);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn completing_a_repeating_reminder_moves_it_and_logs_the_occurrence() {
        let (store, root) = temp_store("repeat");
        let rent = store
            .insert_reminder(
                &NewReminder {
                    title: "Pay rent".into(),
                    due: Some(Due::at(date(2026, 12, 1), 9 * 60)),
                    repeat: Some(Repeat {
                        rrule: "FREQ=MONTHLY;BYMONTHDAY=1".into(),
                        from_completion: false,
                    }),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        let before = store.reminder_snapshot(&[rent]).unwrap();
        let outcome = store
            .complete_reminder(rent, 100, date(2026, 12, 1))
            .unwrap();
        assert_eq!(
            outcome,
            Completion::Moved(Due::at(date(2027, 1, 1), 9 * 60))
        );
        let row = store.reminder(rent).unwrap().unwrap();
        assert!(!row.is_done());
        let logged: i64 = store
            .with_db(|conn| {
                Ok(
                    conn.query_row("SELECT count(*) FROM reminder_completion", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(logged, 1);
        // Undo puts the date back and takes the log entry away.
        store.restore_reminders(&before).unwrap();
        let row = store.reminder(rent).unwrap().unwrap();
        assert_eq!(row.due, Some(Due::at(date(2026, 12, 1), 9 * 60)));
        let logged: i64 = store
            .with_db(|conn| {
                Ok(
                    conn.query_row("SELECT count(*) FROM reminder_completion", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(logged, 0);

        let once = store
            .insert_reminder(
                &NewReminder {
                    title: "Once".into(),
                    ..Default::default()
                },
                2,
            )
            .unwrap();
        assert_eq!(
            store
                .complete_reminder(once, 200, date(2026, 12, 1))
                .unwrap(),
            Completion::Done
        );
        assert!(store.reminder(once).unwrap().unwrap().is_done());
        assert!(store.reminders(&ReminderList::Inbox, false).unwrap().len() == 1);
        store.uncomplete_reminder(once).unwrap();
        assert_eq!(
            store.reminders(&ReminderList::Inbox, false).unwrap().len(),
            2
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reordering_swaps_neighbours_and_projects_archive() {
        let (store, root) = temp_store("order");
        let ids: Vec<i64> = ["a", "b", "c"]
            .iter()
            .map(|title| {
                store
                    .insert_reminder(
                        &NewReminder {
                            title: title.to_string(),
                            ..Default::default()
                        },
                        1,
                    )
                    .unwrap()
            })
            .collect();
        assert!(store.move_reminder(ids[2], &ids, -1).unwrap());
        let order: Vec<String> = store
            .reminders(&ReminderList::Inbox, false)
            .unwrap()
            .into_iter()
            .map(|r| r.title)
            .collect();
        assert_eq!(order, vec!["a", "c", "b"]);
        assert!(!store.move_reminder(ids[0], &ids, -1).unwrap());

        let errands = store.insert_project("Errands", None, None, 1).unwrap();
        let shops = store
            .insert_project("Shops", None, Some(errands), 1)
            .unwrap();
        let deeper = store
            .insert_project("Deeper", None, Some(shops), 1)
            .unwrap();
        let projects = store.projects(false).unwrap();
        assert_eq!(
            projects.iter().find(|p| p.id == deeper).unwrap().parent_id,
            Some(errands),
            "one level of nesting"
        );
        store.set_project_archived(errands, true).unwrap();
        assert!(store.projects(false).unwrap().is_empty());
        assert_eq!(store.projects(true).unwrap().len(), 3);
        let section = store.insert_section(errands, "Groceries").unwrap();
        assert_eq!(store.sections(errands).unwrap()[0].id, section);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }
}
