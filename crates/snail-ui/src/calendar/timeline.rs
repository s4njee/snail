//! Pure planning geometry for the single-day Timeline (backlog-calendar C5).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::{Interval, pack_overlaps};

pub const DAY: i32 = 24 * 60;
pub const SNAP: i32 = 5;
pub const DEFAULT_DURATION: i32 = 30;
pub const MIN_NODE: f32 = 52.0;
pub const MAX_NODE: f32 = 220.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Node<T> {
    pub id: T,
    pub minutes: Range<i32>,
    pub top: f32,
    pub height: f32,
    pub left: f32,
    pub width: f32,
}

#[derive(Clone, Debug)]
pub struct Timeline<T> {
    pub nodes: Vec<Node<T>>,
    pub gaps: Vec<Range<i32>>,
    pub wake: Range<i32>,
    axis: Vec<(i32, f32)>,
}

impl<T: Clone> Timeline<T> {
    pub fn new(items: &[Interval<T>], wake: Range<i32>) -> Self {
        Self::with_now(items, wake, None)
    }

    pub fn with_now(items: &[Interval<T>], wake: Range<i32>, now: Option<i32>) -> Self {
        let wake_start = wake.start.clamp(0, DAY - SNAP);
        let wake = wake_start..wake.end.clamp(wake_start + SNAP, DAY);
        let items: Vec<_> = items
            .iter()
            .filter_map(|item| {
                let start = item.start.clamp(0, i64::from(DAY));
                let end = item.end.clamp(0, i64::from(DAY));
                (start < end).then(|| Interval {
                    id: item.id.clone(),
                    start,
                    end,
                })
            })
            .collect();
        let packed = pack_overlaps(&items);
        let mut boundaries = BTreeSet::from([wake.start, wake.end]);
        let mut starting = BTreeMap::<i32, i32>::new();
        let mut ending = BTreeMap::<i32, Vec<i32>>::new();
        for node in &packed {
            let (start, end) = (node.start as i32, node.end as i32);
            boundaries.extend([start, end]);
            *starting.entry(start).or_default() += 1;
            ending.entry(end).or_default().push(start);
        }
        if let Some(now) = now.filter(|&now| {
            now < boundaries.first().copied().unwrap_or(wake.start)
                || now > boundaries.last().copied().unwrap_or(wake.end)
        }) {
            boundaries.insert(now.clamp(0, DAY));
        }

        // A monotonic piecewise scale keeps long stretches compact while making short items
        // readable. At each end, allocate enough room for every node ending at that minute.
        // Two adjacent nodes in a packed column therefore never obscure one another.
        let mut axis = Vec::with_capacity(boundaries.len());
        let mut positions = BTreeMap::<i32, f32>::new();
        let mut gaps = Vec::new();
        let mut active = 0i32;
        let mut y = 0.0f32;
        let mut prev = None;
        for minute in boundaries {
            if let Some(previous) = prev {
                let span = (minute - previous) as f32;
                y += if active > 0 {
                    (span * 1.25).min(MAX_NODE)
                } else {
                    if previous >= wake.start && minute <= wake.end {
                        gaps.push(previous..minute);
                    }
                    if span >= 15.0 {
                        (span * 0.28).clamp(46.0, 125.0)
                    } else {
                        (span * 0.82).max(2.0)
                    }
                };
            }
            if let Some(starts) = ending.get(&minute) {
                for start in starts {
                    y = y.max(positions[start] + MIN_NODE + 3.0);
                }
                active -= starts.len() as i32;
            }
            active += starting.get(&minute).copied().unwrap_or(0);
            positions.insert(minute, y);
            axis.push((minute, y));
            prev = Some(minute);
        }
        let nodes = packed
            .into_iter()
            .map(|item| {
                let (start, end) = (item.start as i32, item.end as i32);
                let top = positions[&start];
                Node {
                    id: item.id,
                    minutes: start..end,
                    top,
                    height: (positions[&end] - top - 3.0).clamp(MIN_NODE, MAX_NODE),
                    left: item.left_fraction,
                    width: item.width_fraction,
                }
            })
            .collect();
        Self {
            nodes,
            gaps,
            wake,
            axis,
        }
    }

    pub fn height(&self) -> f32 {
        self.axis.last().map_or(0.0, |(_, y)| *y)
    }

    pub fn y_at(&self, minute: i32) -> f32 {
        let right = self.axis.partition_point(|(at, _)| *at < minute);
        if right == 0 {
            return 0.0;
        }
        if right == self.axis.len() {
            return self.height();
        }
        let (a, y) = self.axis[right - 1];
        let (b, end) = self.axis[right];
        y + (end - y) * (minute - a) as f32 / (b - a) as f32
    }

    /// Invert the same compressed axis the user sees before snapping to five minutes.
    pub fn minute_at(&self, y: f32) -> i32 {
        let right = self.axis.partition_point(|(_, at)| *at < y);
        if right == 0 {
            return self.axis[0].0;
        }
        if right == self.axis.len() {
            return self.axis[right - 1].0;
        }
        let (a, top) = self.axis[right - 1];
        let (b, end) = self.axis[right];
        snap((a as f32 + (b - a) as f32 * (y - top) / (end - top)).round() as i32)
    }

    pub fn free_minutes(&self) -> i32 {
        self.gaps.iter().map(|gap| gap.end - gap.start).sum()
    }

    pub fn first_fit(&self, not_before: i32, duration: i32) -> Option<i32> {
        let duration = duration.clamp(1, DAY);
        self.gaps.iter().find_map(|gap| {
            let start = (gap.start.max(not_before) + SNAP - 1).div_euclid(SNAP) * SNAP;
            (start + duration <= gap.end).then_some(start)
        })
    }
}

pub fn snap(minute: i32) -> i32 {
    ((minute.clamp(0, DAY) + SNAP / 2) / SNAP * SNAP).min(DAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: char, start: i64, end: i64) -> Interval<char> {
        Interval { id, start, end }
    }

    #[test]
    fn sums_free_time_only_inside_the_waking_day_and_never_double_counts_overlaps() {
        let line = Timeline::new(
            &[
                item('a', 410, 445),
                item('b', 442, 475),
                item('c', 580, 585),
                item('d', 700, 715),
            ],
            420..700,
        );
        assert_eq!(line.gaps, [475..580, 585..700]);
        assert_eq!(line.free_minutes(), 220);
        assert_eq!(line.first_fit(477, 100), Some(480));
        assert_eq!(line.first_fit(477, 105), Some(585));
        assert_eq!(line.first_fit(477, 116), None);
    }

    #[test]
    fn short_nodes_stay_readable_long_nodes_are_capped_and_crossing_nodes_share_columns() {
        let line = Timeline::new(
            &[
                item('a', 430, 900),
                item('b', 435, 436),
                item('c', 436, 441),
            ],
            420..1080,
        );
        let node = |id| line.nodes.iter().find(|node| node.id == id).unwrap();
        assert_ne!(node('a').left, node('b').left);
        assert_eq!(node('b').left, node('c').left);
        assert!(node('b').height >= MIN_NODE);
        assert!(node('b').top + node('b').height <= node('c').top);
        assert_eq!(node('a').height, MAX_NODE);
        for time in [420, 425, 435, 505, 825, 1015, 1080] {
            assert_eq!(line.minute_at(line.y_at(time)), time);
        }
        assert_eq!(line.minute_at(line.y_at(507)), 505);
        assert_eq!(line.minute_at(line.y_at(508)), 510);
    }

    #[test]
    fn an_empty_day_can_be_planned_and_a_gap_never_ends_outside_waking_hours() {
        let line = Timeline::<u8>::new(&[], 420..1350);
        assert_eq!(line.gaps, [420..1350]);
        assert_eq!(line.first_fit(900, 30), Some(900));
        assert_eq!(line.first_fit(1321, 30), None);
        assert_eq!(line.minute_at(-200.0), 420);
        assert_eq!(line.minute_at(1000.0), 1350);
        let after_hours = Timeline::<u8>::with_now(&[], 420..1350, Some(1390));
        assert_eq!(after_hours.free_minutes(), line.free_minutes());
        assert_eq!(after_hours.minute_at(after_hours.height()), 1390);
    }
}
