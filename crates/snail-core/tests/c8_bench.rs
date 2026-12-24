//! Backlog C8.2: quick add parses in under 1 ms a keystroke, and a 10,000-item reminder list
//! loads fast enough to scroll. Also plan.md §4's recurrence budget, which quick add shares: a
//! phrase that repeats is expanded to find its first date.
//!
//! ```sh
//! cargo test --release -p snail-core --test c8_bench -- --ignored --nocapture
//! ```
//!
//! `SNAIL_C8_BENCH=<dir>` keeps the generated reminder store, so the app can open the same list:
//!
//! ```sh
//! SNAIL_CONFIG_DIR=<dir>/config SNAIL_CACHE_DIR=<dir>/cache SNAIL_NO_SYNC=1 SNAIL_OVERLAY=1 \
//!     SNAIL_OPEN_CALENDAR=project:1 target/release/snail
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Days, NaiveDate};
use snail_core::calendar::CalendarEvent;
use snail_core::ical::expand_event_between;
use snail_core::paths::Paths;
use snail_core::quickadd::{Mode, parse};
use snail_core::reminders::Due;
use snail_core::store::{NewReminder, ReminderList, Store};

const KEYSTROKE: Duration = Duration::from_millis(1);
/// The Linux budget; macOS has 1 ms.
const RECURRENCE: Duration = Duration::from_millis(3);
const REMINDERS: usize = 10_000;

fn percentile(sorted: &[Duration], share: f64) -> Duration {
    sorted[((sorted.len() - 1) as f64 * share).round() as usize]
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn quick_add_parses_within_a_keystroke() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
    let long = format!(
        "{} every other tuesday at 4:30pm for 45 min #Home_renovation @errands @phone p1 {{jan 14}}",
        "Call the plumber about the kitchen sink and the bathroom tap ".repeat(8)
    );
    let phrases = [
        "Pay rent every 1st #Home p1",
        "Lunch with Maya tomorrow at noon for 1h at Cafe Luna",
        "Draft Q1 plan next monday 11am for 1 hour @work {jan 14}",
        "May newsletter 12/03 in 2 hours",
        "Standup every weekday at 9am",
        "Water the plants every! 3 days",
        &long,
    ];
    let mut worst = Duration::ZERO;
    for mode in [Mode::Reminder, Mode::Event] {
        for phrase in phrases {
            // Every prefix, as typing the phrase would parse it. The median of a few repeats is
            // that keystroke's time, so a scheduler pause is not mistaken for a slow phrase.
            let mut keystrokes: Vec<Duration> = phrase
                .char_indices()
                .map(|(at, letter)| {
                    let typed = &phrase[..at + letter.len_utf8()];
                    let mut repeats: Vec<Duration> = (0..9)
                        .map(|_| {
                            let started = Instant::now();
                            std::hint::black_box(parse(typed, today, mode, &[]));
                            started.elapsed()
                        })
                        .collect();
                    repeats.sort();
                    repeats[4]
                })
                .collect();
            keystrokes.sort();
            let slowest = *keystrokes.last().unwrap();
            println!(
                "{mode:?} {:>3} characters  p50 {:>6.3} ms  slowest {:>6.3} ms  {:.40}",
                phrase.len(),
                ms(percentile(&keystrokes, 0.5)),
                ms(slowest),
                phrase
            );
            worst = worst.max(slowest);
        }
    }
    assert!(worst < KEYSTROKE, "a keystroke took {worst:?}");
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn a_year_of_a_series_expands_within_budget() {
    const YEAR: i64 = 365 * 86_400;
    // A Monday at 15:00 UTC.
    const START: i64 = 1_767_625_200;
    let mut over = Vec::new();
    for (name, rrule) in [
        ("weekly", "FREQ=WEEKLY"),
        ("every weekday", "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
        ("monthly", "FREQ=MONTHLY;BYMONTHDAY=5"),
        ("weekly, 52 times", "FREQ=WEEKLY;COUNT=52"),
    ] {
        let event = CalendarEvent {
            remote_id: "series".into(),
            start_utc: Some(START),
            end_utc: Some(START + 3_600),
            tz: Some("America/New_York".into()),
            rrule: Some(rrule.into()),
            ..Default::default()
        };
        let mut found = 0;
        let mut times: Vec<Duration> = (0..20)
            .map(|_| {
                let started = Instant::now();
                found = expand_event_between(&event, START, START + YEAR)
                    .unwrap()
                    .len();
                started.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "{name:<18} {found:>4} in a year  p50 {:>7.3} ms  slowest {:>7.3} ms",
            ms(percentile(&times, 0.5)),
            ms(*times.last().unwrap())
        );
        if percentile(&times, 0.5) > RECURRENCE {
            over.push(name);
        }
    }
    assert!(over.is_empty(), "over {RECURRENCE:?}: {}", over.join(", "));
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn ten_thousand_reminders_load() {
    let keep = std::env::var_os("SNAIL_C8_BENCH").map(PathBuf::from);
    let dir = keep.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("snail-c8-bench-{}", std::process::id()))
    });
    let store = Store::open(&Paths {
        config: dir.join("config"),
        cache: dir.join("cache"),
        log: dir.join("log"),
    })
    .unwrap();
    let today = chrono::Local::now().date_naive();
    if store
        .reminders(&ReminderList::All, true)
        .unwrap()
        .is_empty()
    {
        let project = store.insert_project("Everything", None, None, 0).unwrap();
        for index in 0..REMINDERS {
            store
                .insert_reminder(
                    &NewReminder {
                        title: format!("Reminder {index}: call back about the order"),
                        project_id: Some(project),
                        priority: Some(1 + (index % 4) as u8),
                        due: (index % 3 != 0).then(|| {
                            Due::on(
                                today
                                    .checked_add_days(Days::new(index as u64 % 365))
                                    .unwrap(),
                            )
                        }),
                        labels: if index % 5 == 0 {
                            vec!["errands".into()]
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    },
                    0,
                )
                .unwrap();
        }
    }
    let project = store.projects(false).unwrap()[0].id;
    for (name, list, expected) in [
        ("project", ReminderList::Project(project), Some(REMINDERS)),
        ("everything", ReminderList::All, Some(REMINDERS)),
        ("today", ReminderList::Today(today), None),
        ("search", ReminderList::Search("order".into()), None),
    ] {
        let mut times = Vec::new();
        let mut rows = 0;
        for _ in 0..20 {
            let started = Instant::now();
            rows = store.reminders(&list, false).unwrap().len();
            times.push(started.elapsed());
        }
        times.sort();
        println!(
            "{name:<12} {rows:>6} rows  p50 {:>7.1} ms  slowest {:>7.1} ms",
            ms(percentile(&times, 0.5)),
            ms(*times.last().unwrap())
        );
        if let Some(expected) = expected {
            assert_eq!(rows, expected);
        }
    }
    drop(store);
    if keep.is_none() {
        let _ = std::fs::remove_dir_all(dir);
    }
}
