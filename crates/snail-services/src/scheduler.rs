//! Provider-neutral background sync scheduling (plan.md E16.1-E16.4).
//!
//! The scheduler deliberately knows nothing about GPUI or a concrete provider. It owns cadence,
//! jitter, offline suspension, retry backoff and per-account concurrency while callers own the
//! actual work. Keeping this policy in one place prevents mail and calendar from slowly acquiring
//! incompatible retry loops.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const FAR_FUTURE: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const DEFAULT_RETRY_CAP: Duration = Duration::from_secs(64);
const MAX_CONCURRENCY: usize = 5;
const INITIAL_CONCURRENCY: usize = 4;
const RECOVERY_SUCCESSES: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScheduleKey {
    pub account_id: i64,
    pub collection: String,
}

impl ScheduleKey {
    pub fn new(account_id: i64, collection: impl Into<String>) -> Self {
        Self {
            account_id,
            collection: collection.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    /// The network cannot currently carry provider traffic. All timers pause until reconnect.
    Offline,
    /// A retryable provider response, such as usageLimits, 429, or a 5xx.
    Retryable,
    /// A concurrency-specific throttle. This also reduces the account's request parallelism.
    ConcurrencyLimited,
    /// Authentication or policy requires user action. It does not retry on a timer.
    Terminal,
}

#[derive(Clone, Debug)]
struct Entry {
    base: Duration,
    due: Instant,
    failures: u8,
    suspended: bool,
}

#[derive(Clone, Copy, Debug)]
struct Concurrency {
    current: usize,
    clean_runs: u8,
}

/// A collection-aware schedule shared by all providers.
#[derive(Debug)]
pub struct SyncScheduler {
    entries: HashMap<ScheduleKey, Entry>,
    concurrency: HashMap<i64, Concurrency>,
    online: bool,
    foreground: bool,
    on_battery: bool,
    retry_cap: Duration,
}

impl Default for SyncScheduler {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            concurrency: HashMap::new(),
            online: true,
            foreground: true,
            on_battery: false,
            retry_cap: DEFAULT_RETRY_CAP,
        }
    }
}

impl SyncScheduler {
    pub fn register(&mut self, key: ScheduleKey, base: Duration, now: Instant) {
        self.concurrency
            .entry(key.account_id)
            .or_insert(Concurrency {
                current: INITIAL_CONCURRENCY,
                clean_runs: 0,
            });
        self.entries
            .entry(key)
            .or_insert(Entry {
                base,
                due: now,
                failures: 0,
                suspended: false,
            })
            .base = base;
    }

    pub fn remove_account(&mut self, account_id: i64) {
        self.entries.retain(|key, _| key.account_id != account_id);
        self.concurrency.remove(&account_id);
    }

    pub fn retain(&mut self, keys: &HashSet<ScheduleKey>) {
        self.entries.retain(|key, _| keys.contains(key));
        let accounts: HashSet<i64> = keys.iter().map(|key| key.account_id).collect();
        self.concurrency
            .retain(|account_id, _| accounts.contains(account_id));
    }

    pub fn suspend_account(&mut self, account_id: i64) {
        for (key, entry) in &mut self.entries {
            if key.account_id == account_id {
                entry.suspended = true;
            }
        }
    }

    pub fn resume_account(&mut self, account_id: i64, now: Instant) {
        for (key, entry) in &mut self.entries {
            if key.account_id == account_id {
                entry.suspended = false;
                entry.failures = 0;
                entry.due = now;
            }
        }
    }

    pub fn due_accounts(&self, now: Instant) -> HashSet<i64> {
        if !self.online {
            return HashSet::new();
        }
        self.entries
            .iter()
            .filter(|(_, entry)| !entry.suspended && entry.due <= now)
            .map(|(key, _)| key.account_id)
            .collect()
    }

    /// Foreground transitions nudge work once. They do not rewrite the lasting cadence.
    pub fn set_foreground(&mut self, foreground: bool, now: Instant) {
        let became_foreground = foreground && !self.foreground;
        self.foreground = foreground;
        if became_foreground && self.online {
            for (key, entry) in &mut self.entries {
                if !entry.suspended {
                    entry.due = entry.due.min(now + jitter(key, Duration::from_millis(750)));
                }
            }
        }
    }

    pub fn set_on_battery(&mut self, on_battery: bool) {
        self.on_battery = on_battery;
    }

    /// Going offline is a normal state: no retry budget is spent. Reconnect nudges all eligible
    /// collections promptly, with a small stable jitter to avoid a simultaneous burst.
    pub fn set_online(&mut self, online: bool, now: Instant) {
        let reconnected = online && !self.online;
        self.online = online;
        if reconnected {
            for (key, entry) in &mut self.entries {
                if !entry.suspended {
                    entry.due = now + jitter(key, Duration::from_secs(2));
                }
            }
        }
    }

    pub fn is_online(&self) -> bool {
        self.online
    }

    pub fn mark_success(&mut self, account_id: i64, now: Instant) {
        let foreground = self.foreground;
        let on_battery = self.on_battery;
        for (key, entry) in &mut self.entries {
            if key.account_id != account_id {
                continue;
            }
            entry.failures = 0;
            let cadence = effective_cadence(entry.base, foreground, on_battery);
            entry.due = now + cadence + jitter(key, cadence / 10);
        }
        let state = self.concurrency.entry(account_id).or_insert(Concurrency {
            current: INITIAL_CONCURRENCY,
            clean_runs: 0,
        });
        state.clean_runs = state.clean_runs.saturating_add(1);
        if state.clean_runs >= RECOVERY_SUCCESSES && state.current < MAX_CONCURRENCY {
            state.current += 1;
            state.clean_runs = 0;
        }
    }

    pub fn mark_failure(&mut self, account_id: i64, class: FailureClass, now: Instant) {
        if class == FailureClass::Offline {
            self.set_online(false, now);
            return;
        }
        if class == FailureClass::Terminal {
            self.suspend_account(account_id);
            return;
        }
        if class == FailureClass::ConcurrencyLimited {
            let state = self.concurrency.entry(account_id).or_insert(Concurrency {
                current: INITIAL_CONCURRENCY,
                clean_runs: 0,
            });
            state.current = (state.current / 2).max(1);
            state.clean_runs = 0;
        }
        for (key, entry) in &mut self.entries {
            if key.account_id != account_id {
                continue;
            }
            entry.failures = entry.failures.saturating_add(1);
            entry.due = now + retry_delay(entry.failures, key, self.retry_cap);
        }
    }

    pub fn concurrency(&self, account_id: i64) -> usize {
        self.concurrency
            .get(&account_id)
            .map_or(INITIAL_CONCURRENCY, |state| state.current)
    }

    pub fn force_account(&mut self, account_id: i64, now: Instant) {
        self.resume_account(account_id, now);
    }

    #[cfg(test)]
    fn due_for(&self, key: &ScheduleKey) -> Instant {
        self.entries[key].due
    }
}

fn effective_cadence(base: Duration, foreground: bool, on_battery: bool) -> Duration {
    if base.is_zero() {
        return FAR_FUTURE;
    }
    let activity_factor = if foreground { 1 } else { 3 };
    let battery_factor = if on_battery { 2 } else { 1 };
    base.saturating_mul(activity_factor * battery_factor)
}

pub fn retry_delay(attempt: u8, key: &ScheduleKey, cap: Duration) -> Duration {
    let exponent = u32::from(attempt.min(5));
    let base = Duration::from_secs(2_u64.pow(exponent));
    (base + jitter(key, Duration::from_secs(1))).min(cap)
}

fn jitter(key: &ScheduleKey, spread: Duration) -> Duration {
    if spread.is_zero() {
        return Duration::ZERO;
    }
    let mut hash = key.account_id.unsigned_abs().wrapping_mul(0x9E37_79B1);
    for byte in key.collection.bytes() {
        hash = hash.rotate_left(5) ^ u64::from(byte);
    }
    let max_ms = spread.as_millis().min(u128::from(u64::MAX)) as u64;
    Duration::from_millis(hash % (max_ms.saturating_add(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_each_collection_with_stable_jitter() {
        let now = Instant::now();
        let mut scheduler = SyncScheduler::default();
        let mail = ScheduleKey::new(7, "mail");
        let calendar = ScheduleKey::new(7, "calendar:work");
        scheduler.register(mail.clone(), Duration::from_secs(60), now);
        scheduler.register(calendar.clone(), Duration::from_secs(120), now);
        assert_eq!(scheduler.due_accounts(now), HashSet::from([7]));
        scheduler.mark_success(7, now);
        assert!(scheduler.due_for(&mail) >= now + Duration::from_secs(60));
        assert!(scheduler.due_for(&calendar) >= now + Duration::from_secs(120));
        assert_ne!(scheduler.due_for(&mail), scheduler.due_for(&calendar));
    }

    #[test]
    fn background_and_battery_are_progressively_slower() {
        let now = Instant::now();
        let key = ScheduleKey::new(1, "mail");
        let mut foreground = SyncScheduler::default();
        foreground.register(key.clone(), Duration::from_secs(10), now);
        foreground.mark_success(1, now);

        let mut background = SyncScheduler::default();
        background.register(key.clone(), Duration::from_secs(10), now);
        background.set_foreground(false, now);
        background.mark_success(1, now);

        let mut battery = SyncScheduler::default();
        battery.register(key.clone(), Duration::from_secs(10), now);
        battery.set_foreground(false, now);
        battery.set_on_battery(true);
        battery.mark_success(1, now);
        assert!(background.due_for(&key) > foreground.due_for(&key));
        assert!(battery.due_for(&key) > background.due_for(&key));
    }

    #[test]
    fn offline_pauses_and_reconnect_nudges() {
        let now = Instant::now();
        let mut scheduler = SyncScheduler::default();
        scheduler.register(ScheduleKey::new(1, "mail"), Duration::from_secs(60), now);
        scheduler.set_online(false, now);
        assert!(
            scheduler
                .due_accounts(now + Duration::from_secs(600))
                .is_empty()
        );
        scheduler.set_online(true, now + Duration::from_secs(600));
        assert_eq!(
            scheduler.due_accounts(now + Duration::from_secs(603)),
            HashSet::from([1])
        );
    }

    #[test]
    fn retry_is_exponential_and_capped() {
        let key = ScheduleKey::new(1, "mail");
        let cap = Duration::from_secs(32);
        let delays: Vec<_> = (1..=8).map(|n| retry_delay(n, &key, cap)).collect();
        assert!(delays.windows(2).all(|pair| pair[1] >= pair[0]));
        assert_eq!(*delays.last().unwrap(), cap);
    }

    #[test]
    fn concurrency_halves_then_recovers_slowly() {
        let now = Instant::now();
        let mut scheduler = SyncScheduler::default();
        scheduler.register(ScheduleKey::new(9, "mail"), Duration::from_secs(60), now);
        assert_eq!(scheduler.concurrency(9), 4);
        scheduler.mark_failure(9, FailureClass::ConcurrencyLimited, now);
        assert_eq!(scheduler.concurrency(9), 2);
        scheduler.mark_success(9, now);
        scheduler.mark_success(9, now);
        assert_eq!(scheduler.concurrency(9), 2);
        scheduler.mark_success(9, now);
        assert_eq!(scheduler.concurrency(9), 3);
    }

    #[test]
    fn terminal_failure_stays_suspended_until_explicit_resume() {
        let now = Instant::now();
        let mut scheduler = SyncScheduler::default();
        scheduler.register(ScheduleKey::new(3, "mail"), Duration::from_secs(60), now);
        scheduler.mark_failure(3, FailureClass::Terminal, now);
        assert!(scheduler.due_accounts(now + FAR_FUTURE).is_empty());
        scheduler.resume_account(3, now);
        assert_eq!(scheduler.due_accounts(now), HashSet::from([3]));
    }
}
