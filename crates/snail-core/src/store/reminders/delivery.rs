//! Persistent alert queue for user reminders. Event alerts and this ledger are serviced by the
//! same scheduler. Keeping fired rows makes a restart or a move/undo safe without preventing
//! a different occurrence from getting its own alert.

use std::collections::{BTreeMap, HashSet};

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReminderItemDelivery {
    pub id: i64,
    pub reminder_id: i64,
    pub occurrence: String,
    pub title: String,
    pub due_utc: i64,
}

impl Reminder {
    /// Includes the due fields: actions on a notification before postponement must not affect the
    /// newly scheduled occurrence. Names use IANA IDs and do not include the separator.
    fn delivery_key(&self) -> String {
        if let Some(due) = &self.due {
            format!(
                "{}|{}|{}|{}",
                self.recurrence.index,
                due.date,
                due.minute
                    .map_or_else(String::new, |minute| minute.to_string()),
                due.tz.as_deref().unwrap_or_default()
            )
        } else {
            format!("{}|undated", self.recurrence.index)
        }
    }

    fn intended_alerts(&self, timezone: &str) -> BTreeMap<(String, String), i64> {
        let mut result = BTreeMap::new();
        let occurrence = self.delivery_key();
        if let Some(due) = &self.due
            && let Some(at) = if due.minute.is_some() {
                due.instant(timezone)
            } else {
                // An explicitly configured relative alert on a floating date counts from 9am
                // in the viewing zone. A floating date never gets an automatic alert.
                Due::at(due.date, 9 * 60).instant(timezone)
            }
        {
            let default = (due.minute.is_some() && !self.mute_default_alert).then_some(&0);
            for minutes in self.alerts.iter().chain(default) {
                let when = at.saturating_sub(minutes.saturating_mul(60));
                result
                    .entry((occurrence.clone(), format!("relative:{minutes}")))
                    .or_insert(when);
            }
        }
        for at in &self.absolute_alerts {
            // An explicit absolute instant applies once, not again on every recurrence.
            result
                .entry(("absolute".to_string(), format!("instant:{at}")))
                .or_insert(*at);
        }
        result
    }
}

impl Store {
    pub fn tick_reminder_item_deliveries(
        &self,
        now: i64,
        earliest: i64,
        horizon: i64,
        timezone: &str,
        limit: usize,
    ) -> Result<Vec<ReminderItemDelivery>> {
        self.transaction(|tx| {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM reminder_item r WHERE r.completed_at IS NULL
                 AND (r.due_minute IS NOT NULL OR (r.due_date IS NOT NULL AND r.alerts IS NOT NULL)
                    OR r.absolute_alerts IS NOT NULL){ACTIVE_PROJECT}"
            ))?;
            let rows = stmt.query_map([], reminder_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut active = std::collections::HashMap::new();
            let mut insert = tx.prepare_cached(
                "INSERT INTO reminder_item_delivery (reminder_id, occurrence_key, alert_key, due_utc)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(reminder_id, occurrence_key, alert_key)
                 DO UPDATE SET due_utc = excluded.due_utc WHERE fired_at IS NULL AND snoozed = 0"
            )?;
            for reminder in rows {
                let alerts = reminder.intended_alerts(timezone);
                let mut active_alerts = HashSet::new();
                for ((occurrence, alert), due) in alerts {
                    if earliest <= due && due <= horizon {
                        insert.execute(params![reminder.id, occurrence, alert, due])?;
                    }
                    // A snooze can extend an otherwise stale base alert, so validate against
                    // the whole active set, not just the time window used for new deliveries.
                    active_alerts.insert((occurrence, alert));
                }
                active.insert(reminder.id, (reminder.delivery_key(), reminder.title, active_alerts));
            }

            let mut deliveries = tx.prepare_cached(
                "SELECT id, reminder_id, occurrence_key, alert_key, due_utc FROM reminder_item_delivery
                 WHERE fired_at IS NULL AND due_utc <= ?1 ORDER BY due_utc, id"
            )?;
            let pending = deliveries.query_map([now], |row| Ok((
                row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?,
                row.get::<_, String>(3)?, row.get::<_, i64>(4)?,
            )))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut due = Vec::new();
            for (id, reminder_id, key, alert, at) in pending {
                if let Some((occurrence, title, active_alerts)) = active.get(&reminder_id)
                    && active_alerts.contains(&(key, alert))
                    && at >= earliest
                {
                    if due.len() < limit {
                        due.push(ReminderItemDelivery {
                            id, reminder_id, occurrence: occurrence.clone(), title: title.clone(), due_utc: at,
                        });
                    }
                } else {
                    // Stale, archived, completed or rescheduled. Keep fired rows, but never
                    // present an invalid pending delivery or spend every tick scanning it.
                    tx.execute("DELETE FROM reminder_item_delivery WHERE id = ?1 AND fired_at IS NULL", [id])?;
                }
            }
            Ok(due)
        })
    }

    pub fn acknowledge_reminder_item_deliveries(
        &self,
        deliveries: &[ReminderItemDelivery],
        now: i64,
    ) -> Result<()> {
        self.transaction(|tx| {
            for item in deliveries {
                tx.execute(
                    "UPDATE reminder_item_delivery SET fired_at = ?2
                     WHERE id = ?1 AND due_utc = ?3 AND fired_at IS NULL",
                    params![item.id, now, item.due_utc],
                )?;
            }
            Ok(())
        })
    }

    pub fn snooze_reminder_item_delivery(
        &self,
        delivery: &ReminderItemDelivery,
        until: i64,
    ) -> Result<bool> {
        self.transaction(|tx| {
            let Some(reminder) = action_target(tx, delivery)? else { return Ok(false); };
            let (key, alert): (String, String) = tx.query_row(
                "SELECT occurrence_key, alert_key FROM reminder_item_delivery WHERE id = ?1 AND reminder_id = ?2",
                params![delivery.id, reminder.id], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if !reminder.intended_alerts("Etc/UTC").contains_key(&(key, alert)) { return Ok(false); }
            Ok(tx.execute(
                "UPDATE reminder_item_delivery SET due_utc = ?3, fired_at = NULL, snoozed = 1
                 WHERE id = ?1 AND reminder_id = ?2 AND due_utc = ?4",
                params![delivery.id, reminder.id, until, delivery.due_utc],
            )? != 0)
        })
    }

    /// Complete only the occurrence in the notification. A parent with open children is completed
    /// alone here, never silently completing its children.
    pub fn complete_notified_reminder(
        &self,
        delivery: &ReminderItemDelivery,
        now: i64,
        today: NaiveDate,
    ) -> Result<Option<ReminderSnapshot>> {
        self.transaction(|tx| {
            let Some(reminder) = action_target(tx, delivery)? else {
                return Ok(None);
            };
            let before = snapshot(tx, &[reminder.id])?;
            complete(tx, &reminder, now, today)?;
            Ok(Some(before))
        })
    }
}

fn action_target(conn: &Connection, delivery: &ReminderItemDelivery) -> Result<Option<Reminder>> {
    let row = conn.query_row(
        &format!("SELECT {COLUMNS} FROM reminder_item r WHERE r.id = ?1 AND r.completed_at IS NULL{ACTIVE_PROJECT}
            AND EXISTS(SELECT 1 FROM reminder_item_delivery WHERE id = ?2 AND due_utc = ?3 AND reminder_id = r.id)"),
        params![delivery.reminder_id, delivery.id, delivery.due_utc], reminder_row,
    ).optional()?;
    Ok(row.filter(|reminder| reminder.delivery_key() == delivery.occurrence))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_manual_and_snoozed_alerts_use_a_single_persistent_delivery_ledger() {
        let store = Store::open_in_memory().unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let due = Due::at(day, 9 * 60);
        let at = due.instant("UTC").unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Prepare for call".into(),
                    due: Some(due),
                    alerts: vec![10, 10],
                    absolute_alerts: vec![at - 3600],
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let tick = |now: i64| {
            store
                .tick_reminder_item_deliveries(now, now - 86_400, now + 7 * 86_400, "UTC", 64)
                .unwrap()
        };
        let alerts = tick(at);
        assert_eq!(
            alerts.iter().map(|alert| alert.due_utc).collect::<Vec<_>>(),
            [at - 3600, at - 600, at]
        );
        assert!(alerts.iter().all(|alert| alert.reminder_id == id));
        store
            .acknowledge_reminder_item_deliveries(&alerts, at)
            .unwrap();
        assert!(tick(at).is_empty());
        assert!(
            store
                .snooze_reminder_item_delivery(&alerts[2], at + 600)
                .unwrap()
        );
        assert!(tick(at + 599).is_empty());
        let snoozed = tick(at + 600);
        assert_eq!(snoozed[0].id, alerts[2].id);
        assert_eq!(snoozed[0].due_utc, at + 600);
        assert!(
            store
                .complete_notified_reminder(&alerts[2], at + 600, day)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .complete_notified_reminder(&snoozed[0], at + 600, day)
                .unwrap()
                .is_some()
        );
        assert!(store.reminder(id).unwrap().unwrap().is_done());
    }

    #[test]
    fn an_alert_for_the_old_time_cannot_complete_a_postponed_occurrence() {
        let store = Store::open_in_memory().unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let due = Due::at(day, 9 * 60);
        let at = due.instant("UTC").unwrap();
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "Postponed".into(),
                    due: Some(due),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let alert = store
            .tick_reminder_item_deliveries(at, at - 86_400, at + 86_400, "UTC", 64)
            .unwrap()
            .remove(0);
        store
            .acknowledge_reminder_item_deliveries(&[alert.clone()], at)
            .unwrap();
        store
            .postpone_reminders(&[id], day.succ_opt().unwrap(), "UTC")
            .unwrap();
        assert!(
            !store
                .snooze_reminder_item_delivery(&alert, at + 600)
                .unwrap()
        );
        assert!(
            store
                .complete_notified_reminder(&alert, at + 600, day)
                .unwrap()
                .is_none()
        );
        assert!(!store.reminder(id).unwrap().unwrap().is_done());
    }
}
