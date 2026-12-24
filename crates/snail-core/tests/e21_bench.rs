//! Browsing mail by month at scale (backlog E21.9).
//!
//! Times the queries the month picker and the month rail make, against a generated store:
//!
//! ```sh
//! B=target/e21-bench
//! SNAIL_CONFIG_DIR=$B/config SNAIL_CACHE_DIR=$B/cache target/debug/snail --generate-fixture --messages 500000
//! SNAIL_E21_BENCH=$B cargo test -p snail-core --test e21_bench -- --ignored --nocapture
//! ```
//!
//! The generator dates every message within a few days of November 2023, so one month holds the
//! whole store — a worst case no real mailbox has. To measure a realistic spread, re-date the
//! copy first (≈ 9.5 years, ~4,400 messages a month):
//!
//! ```sh
//! sqlite3 $B/config/snail.sqlite "UPDATE message SET date = 1400000000 + id * 600"
//! ```
//!
//! The test measures the month holding the median message either way, and only enforces the
//! budget for a realistic spread (no month over 50,000 messages).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use snail_core::months::{self, YearMonth};
use snail_core::paths::Paths;
use snail_core::store::{CountScope, SearchQuery, Store};

/// The picker and the rail load off the UI thread, but a month step should still feel immediate.
const BUDGET: Duration = Duration::from_millis(250);

fn timed<T>(label: &str, work: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    let value = work();
    let elapsed = started.elapsed();
    eprintln!("{label:<46} {:>8.1} ms", elapsed.as_secs_f64() * 1000.0);
    (value, elapsed)
}

#[test]
#[ignore = "needs a generated store: see the module docs"]
fn month_queries_fit_the_budget_at_scale() {
    let dir = PathBuf::from(std::env::var("SNAIL_E21_BENCH").expect("SNAIL_E21_BENCH"));
    let store = Store::open(&Paths {
        config: dir.join("config"),
        cache: dir.join("cache"),
        log: dir.join("log"),
    })
    .unwrap();
    let total: i64 = store
        .with_db(|conn| Ok(conn.query_row("SELECT count(*) FROM message", [], |row| row.get(0))?))
        .unwrap();
    eprintln!("store: {total} messages");
    assert!(total >= 500_000, "generate at least 500k messages");

    let tz: chrono_tz::Tz = "America/New_York".parse().unwrap();
    let median: i64 = store
        .with_db(|conn| {
            Ok(conn.query_row(
                "SELECT date FROM message ORDER BY date LIMIT 1 OFFSET ?1",
                [total / 2],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let month = months::month_of(median, tz);
    eprintln!("month: {}", month.date(1).format("%B %Y").to_string());
    let (start, end) = months::month_range(month, tz);
    let all = CountScope::default();
    let inbox = CountScope {
        account_id: Some(1),
        mailbox_id: Some(1),
    };

    let mut worst = Duration::ZERO;
    let mut busiest = 0;
    for (name, scope) in [("All Mail", all), ("Inbox", inbox)] {
        let (counts, a) = timed(&format!("{name}: picker, 12 month counts"), || {
            store
                .mail_counts(&months::month_boundaries(month.year, tz), &scope)
                .unwrap()
        });
        busiest = busiest.max(counts.iter().copied().max().unwrap_or(0));
        assert_eq!(counts.len(), 12);
        let (_, b) = timed(&format!("{name}: rail, 30 day counts"), || {
            store
                .mail_counts(&months::day_boundaries(month, tz), &scope)
                .unwrap()
        });
        let (_, c) = timed(&format!("{name}: rail, top 8 correspondents"), || {
            store.top_correspondents(start, end, &scope, 8).unwrap()
        });
        let (_, d) = timed(&format!("{name}: picker, date bounds"), || {
            store.mail_date_bounds(&scope).unwrap()
        });
        let (hits, e) = timed(&format!("{name}: list, month scope (25k rows)"), || {
            store
                .search(
                    &SearchQuery {
                        after: Some(start),
                        before: Some(end),
                        mailbox_id: scope.mailbox_id,
                        ..Default::default()
                    },
                    25_000,
                )
                .unwrap()
        });
        assert!(!hits.is_empty());
        worst = worst.max(a + b + c + d).max(e);
    }
    eprintln!(
        "worst single load: {:.1} ms (budget {} ms), busiest month {busiest} messages",
        worst.as_secs_f64() * 1000.0,
        BUDGET.as_millis()
    );
    if busiest > 50_000 {
        eprintln!("the store packs one month unrealistically full; not enforcing the budget");
        return;
    }
    assert!(worst <= BUDGET, "month queries are over budget: {worst:?}");
}
