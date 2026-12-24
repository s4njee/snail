//! App-lifetime calendar reminder service (plan.md E13.7).
//!
//! This entity is not attached to a window. Closing the last window does not discard its timer;
//! durable deliveries are reloaded after sleep or process restart.

use crate::crash::SpawnGuarded as _;
use snail_ui::tr;
use snail_ui::words::tr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, Timelike, Utc};
use futures::{StreamExt, channel::mpsc, future};
use gpui_kit::*;

use snail_core::store::{DueReminder, Store};
use snail_services::reminders::{self, EventSnooze};

use crate::calendar_model::{CalendarModel, DaySummary, Glance};
use crate::notify::{Note, NotificationBackend as _};

pub struct ReminderHub {
    glance: Glance,
    wake: mpsc::Sender<()>,
    _prefs: Subscription,
    _loop: Task<()>,
}

struct Global(Entity<ReminderHub>);
impl gpui_kit::Global for Global {}

impl ReminderHub {
    pub fn install(store: Arc<Store>, cx: &mut App) -> Entity<Self> {
        let hub = cx.new(|cx| Self::new(store, cx));
        cx.set_global(Global(hub.clone()));
        hub
    }

    pub(crate) fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<Global>().map(|global| global.0.clone())
    }

    pub(crate) fn glance(&self) -> &Glance {
        &self.glance
    }

    pub(crate) fn refresh(cx: &App) {
        if let Some(hub) = Self::global(cx) {
            let _ = hub.read(cx).wake.clone().try_send(());
        }
    }

    fn new(store: Arc<Store>, cx: &mut Context<Self>) -> Self {
        let (wake, mut requests) = mpsc::channel::<()>(1);
        let prefs = cx.observe_global::<crate::settings::CalendarPrefs>(|this, _| {
            let _ = this.wake.try_send(());
        });
        let model = CalendarModel::new(store.clone());
        let run = cx.spawn(async move |this, cx| {
            loop {
                let worker_store = store.clone();
                let worker_model = model.clone();
                let settings = cx.update(|cx| crate::settings::calendar(cx));
                let result = cx.background_executor().spawn_guarded(async move {
                    let now = Utc::now().timestamp();
                    let timezone = settings.timezone.clone().unwrap_or_else(CalendarModel::local_timezone);
                    if settings.prune_reminder_history
                        && let Some(cutoff) = Utc::now().checked_sub_months(chrono::Months::new(12))
                        && let Err(error) = worker_store.prune_reminder_history(cutoff.timestamp())
                    {
                        log::warn!("could not prune reminder history: {error:#}");
                    }
                    let plan_day = plan_day(now, &timezone,
                        (settings.plan_my_day && settings.plan_day_notification).then_some(settings.timeline_start))
                        .filter(|day| match worker_store.claim_day_plan_notice(*day) {
                            Ok(claimed) => claimed,
                            Err(error) => { log::warn!("could not claim today's planning notification: {error:#}"); false }
                        });
                    let glance = (|| {
                        let wanted = settings.morning_summary.then(|| {
                            summary_day(now, &timezone, settings.morning_summary_minute)
                        }).flatten();
                        let day = match wanted {
                            Some(day) if !worker_store.has_morning_summary(day)? => Some(day),
                            _ => None,
                        };
                        let (glance, summary) = worker_model.at_a_glance(
                            now, &timezone, settings.show_declined, settings.reminders_in_badge, settings.next_up, day.is_some(),
                        )?;
                        let summary = match day.zip(summary) {
                            Some((day, summary)) if worker_store.claim_morning_summary(day)? => Some((day, summary)),
                            _ => None,
                        };
                        Ok::<_, anyhow::Error>((glance, summary))
                    })();
                    let delivery = reminders::tick_in_zone(&worker_store, now, &timezone).map(|pass| {
                        let event_notes: Vec<_> = pass.due.iter().map(|reminder| {
                            let event = worker_store.event_by_id(reminder.event_id).ok().flatten();
                            let link = event.as_ref().and_then(|row| snail_core::meeting::for_event(&row.event));
                            let starts = event.as_ref().and_then(|row|
                                reminders::occurrence_begins(&row.event, reminder.occurrence_start, &timezone));
                            Note {
                                tag: crate::notify::event_alert_tag(reminder, starts.is_some_and(|at| at > now)),
                                title: reminder.title.clone(),
                                body: match (reminder.due_utc < now.saturating_sub(30), &link) {
                                    (true, _) => tr("Calendar reminder · delivered after wake").into(),
                                    (false, Some(link)) => tr!("Calendar reminder · {service}", service = link.service),
                                    (false, None) => tr("Calendar reminder").into(),
                                },
                                join: link.map(|link| link.service),
                            }
                        }).collect();
                        (worker_store, pass, now, event_notes)
                    });
                    (delivery, plan_day, glance)
                }).await;
                let (delivery, plan_day, glance) = result;
                match glance {
                    Ok((glance, summary)) => {
                        this.update(cx, |this, cx| {
                            if this.glance != glance {
                                this.glance = glance;
                                cx.notify();
                            }
                        }).ok();
                        if let Some((day, summary)) = summary {
                            cx.update(|cx| post_summary(day, &summary, cx));
                        }
                    }
                    Err(error) => log::warn!("could not load calendar at a glance: {error:#}"),
                }
                if let Some(day) = plan_day {
                    cx.update(|cx| cx.post_notification(Note {
                        tag: crate::notify::day_plan_tag(day), title: tr("Plan my day").into(),
                        body: tr("Review overdue reminders and the Inbox, then decide what fits today.").into(), join: None,
                    }));
                }
                match delivery {
                    Ok((worker_store, pass, now, event_notes)) => {
                        let events = pass.due;
                        let items = pass.reminder_items;
                        cx.update(|cx| {
                            for item in &items {
                                cx.post_notification(Note {
                                    tag: crate::notify::reminder_item_tag(item),
                                    title: item.title.clone(),
                                    body: tr("Reminder").into(),
                                    join: None,
                                });
                            }
                            for note in event_notes {
                                cx.post_notification(note);
                            }
                        });
                        cx.background_executor().spawn_guarded(async move {
                            if let Err(error) = worker_store.acknowledge_reminder_item_deliveries(&items, now) {
                                log::warn!("could not acknowledge reminder alert: {error:#}");
                            }
                            if let Err(error) = reminders::acknowledge(&worker_store, &events, now) {
                                log::warn!("could not acknowledge calendar reminder: {error:#}");
                            }
                        }).await;
                    }
                    Err(error) => log::warn!("calendar reminder pass failed: {error:#}"),
                }
                let timer = cx.background_executor().timer(Duration::from_secs(30));
                future::select(Box::pin(timer), Box::pin(requests.next())).await;
            }
        });
        Self {
            glance: Glance::default(),
            wake,
            _prefs: prefs,
            _loop: run,
        }
    }
}

fn plan_day(now: i64, timezone: &str, minute: Option<u16>) -> Option<NaiveDate> {
    let minute = minute?;
    let tz: chrono_tz::Tz = timezone.parse().ok()?;
    let wall = chrono::DateTime::from_timestamp(now, 0)?.with_timezone(&tz);
    let wall_minute = (wall.hour() * 60 + wall.minute()) as u16;
    (minute..minute.saturating_add(120))
        .contains(&wall_minute)
        .then_some(wall.date_naive())
}

fn summary_day(now: i64, timezone: &str, minute: u16) -> Option<NaiveDate> {
    let tz: chrono_tz::Tz = timezone.parse().ok()?;
    let day = chrono::DateTime::from_timestamp(now, 0)?
        .with_timezone(&tz)
        .date_naive();
    let due = snail_core::reminders::Due::at(day, minute.min(1439)).instant(timezone)?;
    // A late launch or short sleep still gets the summary. Don't announce the morning at night.
    (0..7200).contains(&now.saturating_sub(due)).then_some(day)
}

fn post_summary(day: NaiveDate, summary: &DaySummary, cx: &mut App) {
    cx.post_notification(Note {
        tag: crate::notify::morning_summary_tag(day),
        title: tr("Morning summary").into(),
        body: summary.message(),
        join: None,
    });
}

pub(crate) fn snooze_event(
    store: Arc<Store>,
    delivery: DueReminder,
    choice: EventSnooze,
    tag: SharedString,
    cx: &mut App,
) {
    let zone = crate::settings::calendar(cx)
        .timezone
        .unwrap_or_else(CalendarModel::local_timezone);
    let work = cx.background_executor().spawn_guarded(async move {
        reminders::snooze_event_alert(&store, &delivery, choice, Utc::now().timestamp(), &zone)
    });
    cx.spawn(async move |cx| match work.await {
        Ok(true) => cx.update(|cx| {
            cx.dismiss_system_notification(&tag);
            ReminderHub::refresh(cx);
        }),
        Ok(false) => {}
        Err(error) => log::warn!("could not snooze calendar event: {error:#}"),
    })
    .detach();
}

pub fn respond(
    store: Arc<Store>,
    delivery: snail_core::store::ReminderItemDelivery,
    action: Option<&str>,
    cx: &mut App,
) {
    use crate::notify::*;
    use crate::sync_model::{ReminderNotice, SyncHub};
    use chrono::{Days, TimeZone, Utc};
    let open = !matches!(
        action,
        Some(REMINDER_DONE | REMINDER_SNOOZE_10 | REMINDER_SNOOZE_HOUR | REMINDER_SNOOZE_MORNING)
    );
    let id = delivery.reminder_id;
    if open {
        crate::background::show(cx);
        if let Some(hub) = SyncHub::global(cx) {
            hub.update(cx, |hub, cx| {
                hub.notify_reminder(
                    ReminderNotice {
                        id,
                        open: true,
                        undo: None,
                    },
                    cx,
                )
            });
        }
        return;
    }
    let action = action.unwrap_or_default().to_owned();
    let zone = crate::settings::calendar(cx)
        .timezone
        .unwrap_or_else(crate::calendar_model::CalendarModel::local_timezone);
    let work = cx.background_executor().spawn_guarded(async move {
        let now = Utc::now();
        let tz: chrono_tz::Tz = zone.parse().unwrap_or(chrono_tz::UTC);
        let today = now.with_timezone(&tz).date_naive();
        let now = now.timestamp();
        if action == REMINDER_DONE {
            return store.complete_notified_reminder(&delivery, now, today);
        }
        let until = match action.as_str() {
            REMINDER_SNOOZE_10 => now + 600,
            REMINDER_SNOOZE_HOUR => now + 3600,
            REMINDER_SNOOZE_MORNING => today
                .checked_add_days(Days::new(1))
                .and_then(|day| day.and_hms_opt(9, 0, 0))
                .and_then(|wall| tz.from_local_datetime(&wall).earliest())
                .map(|time| time.timestamp())
                .unwrap_or(now + 86_400),
            _ => return Ok(None),
        };
        store.snooze_reminder_item_delivery(&delivery, until)?;
        Ok(None)
    });
    cx.spawn(async move |cx| match work.await {
        Ok(Some(undo)) => cx.update(|cx| {
            ReminderHub::refresh(cx);
            if let Some(hub) = SyncHub::global(cx) {
                hub.update(cx, |hub, cx| {
                    hub.notify_reminder(
                        ReminderNotice {
                            id,
                            open: false,
                            undo: Some(undo),
                        },
                        cx,
                    )
                });
            }
        }),
        Ok(None) => {}
        Err(error) => log::warn!("could not apply reminder notification action: {error:#}"),
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::summary_day;
    use chrono::NaiveDate;
    use snail_core::reminders::Due;

    #[test]
    fn morning_summary_uses_local_time_with_a_bounded_catch_up() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let zone = "America/Chicago";
        let at = Due::at(day, 8 * 60 + 5).instant(zone).unwrap();
        assert_eq!(summary_day(at - 1, zone, 485), None);
        assert_eq!(summary_day(at, zone, 485), Some(day));
        assert_eq!(summary_day(at + 7199, zone, 485), Some(day));
        assert_eq!(summary_day(at + 7200, zone, 485), None);
    }

    #[test]
    fn missing_dst_wall_time_waits_until_the_clock_reaches_its_next_valid_minute() {
        let day = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let zone = "America/Chicago";
        let at = Due::at(day, 3 * 60).instant(zone).unwrap();
        assert_eq!(summary_day(at - 1, zone, 2 * 60 + 15), None);
        assert_eq!(summary_day(at, zone, 2 * 60 + 15), Some(day));
    }
}
