//! Backlog C8.2: laying out a Timeline day of 50 items takes under 2 ms.
//!
//! ```sh
//! cargo test --release -p snail-ui --test c8_timeline_bench -- --ignored --nocapture
//! ```

use std::time::{Duration, Instant};

use snail_ui::calendar::Interval;
use snail_ui::calendar::timeline::Timeline;

const BUDGET: Duration = Duration::from_millis(2);
const RUNS: usize = 2_000;

/// `count` items over a waking day, by how they fall on it.
fn day(count: i64, start: impl Fn(i64) -> i64, minutes: impl Fn(i64) -> i64) -> Vec<Interval<i64>> {
    (0..count)
        .map(|id| Interval {
            id,
            start: start(id),
            end: start(id) + minutes(id),
        })
        .collect()
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn a_day_of_fifty_items_lays_out_within_budget() {
    let days = [
        (
            "one after another",
            day(50, |id| 420 + id * 18, |id| 10 + id % 8),
        ),
        (
            "overlapping in threes",
            day(50, |id| 420 + id * 18, |id| 40 + id % 20),
        ),
        ("all at once", day(50, |_| 600, |_| 60)),
        (
            "500, overlapping",
            day(500, |id| (id * 37) % 1_380, |id| 5 + id % 55),
        ),
    ];
    let mut worst = Duration::ZERO;
    for (name, items) in &days {
        let mut times: Vec<Duration> = (0..RUNS)
            .map(|_| {
                let started = Instant::now();
                let line = Timeline::with_now(items, 420..1_320, Some(615));
                let elapsed = started.elapsed();
                assert_eq!(line.nodes.len(), items.len());
                elapsed
            })
            .collect();
        times.sort();
        let (p50, p99) = (times[RUNS / 2], times[RUNS * 99 / 100]);
        println!(
            "{name:<24} p50 {:>7.3} ms  p99 {:>7.3} ms",
            p50.as_secs_f64() * 1000.0,
            p99.as_secs_f64() * 1000.0
        );
        if items.len() == 50 {
            worst = worst.max(p99);
        }
    }
    assert!(worst < BUDGET, "a day of 50 items took {worst:?}");
}
