//! The background compression worker (backlog E26.4, E26.5): one thread at background priority
//! that runs the object migration (E20.7) and the mail archive's packing, compaction and
//! Recompress (E23), under the user's controls in [`snail_core::activity`].
//!
//! - **Pause** stops it after the objects in hand (or the month being packed) and survives a
//!   restart. Mail that arrives is still stored, compressed inline.
//! - **CPU use** sets the migration's worker threads and, at Low, a duty cycle: after a batch
//!   that took *t* of CPU time it rests 3*t*, holding a quarter of one core on average. At Low
//!   with a backlog, mail that arrives is compressed at zstd 3 until the backlog is clear.
//! - **On battery** it runs at Low when the user leaves that on (the default).
//! - Under E20's low-disk floor it waits, and says so.

use std::sync::Arc;
use std::sync::Once;
use std::time::{Duration, Instant};

use snail_core::activity::{
    self, Activity, CpuUse, EventKind, Job, PauseReason, duty_cycle_rest, thread_cpu_time,
};
use snail_core::store::{ArchiveWork, Store};

/// Let the app open and the first sync start before any background compression.
const MIGRATION_DELAY: Duration = Duration::from_secs(20);
const ARCHIVE_DELAY: Duration = Duration::from_secs(45);
/// Objects per migration batch, per worker.
const BATCH_PER_WORKER: usize = 64;
const IDLE_WAIT: Duration = Duration::from_secs(5 * 60);
const ERROR_WAIT: Duration = Duration::from_secs(10 * 60);
const BATTERY_CHECK: Duration = Duration::from_secs(60);

static STARTED: Once = Once::new();

/// Start the worker, once per process.
pub fn start(store: Arc<Store>) {
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("snail-compress".into())
            .spawn(move || Worker::new(store).run());
        if let Err(error) = spawned {
            log::warn!("background compression could not start: {error}");
        }
    });
}

struct Worker {
    store: Arc<Store>,
    started: Instant,
    /// `None` until the archive job's delay has passed and crash recovery has run; `Some(false)`
    /// when recovery failed and packing is off this session.
    archive_ready: Option<bool>,
    migration_done: bool,
    on_battery: bool,
    battery_checked: Option<Instant>,
    last_paused: Option<PauseReason>,
    last_level: Option<CpuUse>,
    status_checked: Option<Instant>,
    done: u64,
    job: Option<Job>,
}

impl Worker {
    fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            started: Instant::now(),
            archive_ready: None,
            migration_done: false,
            on_battery: false,
            battery_checked: None,
            last_paused: None,
            last_level: None,
            status_checked: None,
            done: 0,
            job: None,
        }
    }

    fn run(mut self) {
        activity::lower_thread_priority();
        sleep(MIGRATION_DELAY);
        loop {
            let wait = self.tick();
            if !wait.is_zero() {
                activity::wait_for_change(wait);
            }
        }
    }

    /// One turn: check the controls, do one batch or month, and say how long to rest.
    fn tick(&mut self) -> Duration {
        let control = activity::control();
        if self
            .battery_checked
            .is_none_or(|at| at.elapsed() >= BATTERY_CHECK)
        {
            self.on_battery = snail_services::calendar_sync::system_on_battery();
            self.battery_checked = Some(Instant::now());
        }
        activity::set_on_battery(self.on_battery && control.low_on_battery);

        if control.paused {
            self.pause(
                PauseReason::User,
                "Paused by you. New mail is still stored.",
            );
            activity::set_inline_cap(None);
            return IDLE_WAIT;
        }
        if let Some(text) = self.low_disk() {
            self.pause(PauseReason::LowDisk, &text);
            return IDLE_WAIT;
        }
        if self.last_paused.take().is_some() {
            activity::note("Resumed.", false);
        }
        let level = control.effective(self.on_battery);
        if self.last_level != Some(level) {
            if self.last_level.is_some() {
                activity::note(
                    format!(
                        "CPU use: {}{}.",
                        level.label(),
                        if level != control.cpu {
                            " while on battery"
                        } else {
                            ""
                        }
                    ),
                    false,
                );
            }
            self.last_level = Some(level);
        }

        let cpu_before = thread_cpu_time();
        let worked = match self.step(level) {
            Ok(worked) => worked,
            Err(error) => {
                activity::note(format!("Background compression stopped: {error:#}"), true);
                activity::set_activity(Activity::Idle);
                return ERROR_WAIT;
            }
        };
        let backlog = !self.migration_done || worked;
        activity::set_inline_cap((level == CpuUse::Low && backlog).then_some(3));
        if !worked {
            if self.job.take().is_some() {
                self.done = 0;
            }
            activity::set_activity(Activity::Idle);
            // Before the archive's start, come back for it rather than sleeping five minutes.
            return match self.archive_ready {
                None => ARCHIVE_DELAY
                    .saturating_sub(self.started.elapsed())
                    .max(Duration::from_secs(1)),
                Some(_) => IDLE_WAIT,
            };
        }
        match level.share() {
            Some(share) => duty_cycle_rest(thread_cpu_time().saturating_sub(cpu_before), share),
            None => Duration::ZERO,
        }
    }

    fn pause(&mut self, reason: PauseReason, text: &str) {
        if self.last_paused != Some(reason) {
            activity::note(text, false);
            self.last_paused = Some(reason);
        }
        activity::set_activity(Activity::Paused(reason));
    }

    fn low_disk(&self) -> Option<String> {
        let root = self.store.cache().archive().map(|archive| archive.root())?;
        let space = snail_core::disk::space(root)?;
        space.is_low().then(|| {
            format!(
                "Paused: low disk, {} free, floor {}.",
                gigabytes(space.available),
                gigabytes(snail_core::disk::floor_bytes(space.total))
            )
        })
    }

    /// One batch of migration, else one month of the archive. Whether there was work.
    fn step(&mut self, level: CpuUse) -> anyhow::Result<bool> {
        if !self.migration_done {
            let workers = level.workers();
            self.set_working(Job::Migrate, None);
            let progress = self.store.migrate_objects_step_with(
                BATCH_PER_WORKER * workers,
                workers,
                &activity::paused,
            )?;
            if progress.complete {
                self.migration_done = true;
                if progress.rewritten > 0 {
                    log::info!(
                        "stored objects compressed: {} rewritten, {} → {} bytes, {} damaged",
                        progress.rewritten,
                        progress.bytes_before,
                        progress.bytes_after,
                        progress.corrupt
                    );
                }
            } else {
                self.done = progress.rewritten + progress.current;
                self.set_working(Job::Migrate, None);
                return Ok(true);
            }
        }
        if !self.archive_step_ready() {
            return Ok(false);
        }
        let store = &self.store;
        let recompressing = store.recompress_to()?.is_some() && !store.recompress_paused()?;
        let codec = store.cache().pack_codec();
        let started = Instant::now();
        let now = current_epoch();
        let work = match store.pack_step(codec, now)? {
            ArchiveWork::Idle => store.compact_step(codec, now)?,
            work => work,
        };
        let micros = started.elapsed().as_micros() as u64;
        let (job, account_id, month, messages, original, stored) = match work {
            ArchiveWork::Idle => return Ok(false),
            ArchiveWork::Packed {
                account_id,
                month,
                messages,
                logical,
                physical,
            } => (Job::Pack, account_id, month, messages, logical, physical),
            ArchiveWork::Compacted {
                account_id,
                month,
                kept,
                logical,
                physical,
                ..
            } => (
                if recompressing {
                    Job::Recompress
                } else {
                    Job::Compact
                },
                account_id,
                month,
                kept,
                logical,
                physical,
            ),
        };
        activity::publish(
            job,
            EventKind::Month {
                account_id,
                month,
                messages,
                original,
                stored,
                codec: codec.label(),
                micros,
            },
        );
        if self.job != Some(job) {
            self.done = 0;
        }
        self.done += 1;
        let total = self.archive_total(job);
        self.set_working(job, total);
        Ok(true)
    }

    fn archive_step_ready(&mut self) -> bool {
        match self.archive_ready {
            Some(ready) => ready,
            None if self.started.elapsed() < ARCHIVE_DELAY => false,
            None => {
                let ready = match self.store.recover_archive() {
                    Ok(()) => true,
                    Err(error) => {
                        activity::note(
                            format!("Mail archive recovery failed; packing is off: {error:#}"),
                            true,
                        );
                        false
                    }
                };
                self.archive_ready = Some(ready);
                ready
            }
        }
    }

    /// Months or packs still to go, read at most every five seconds.
    fn archive_total(&mut self, job: Job) -> Option<u64> {
        if self
            .status_checked
            .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return match activity::status().activity {
                Activity::Working { total, .. } => total,
                _ => None,
            };
        }
        self.status_checked = Some(Instant::now());
        let status = self.store.archive_status(current_epoch()).ok()?;
        let left = match job {
            Job::Recompress => status.packs_to_recompress,
            Job::Pack => status.months_waiting,
            _ => return None,
        };
        Some(self.done + left)
    }

    fn set_working(&mut self, job: Job, total: Option<u64>) {
        self.job = Some(job);
        activity::set_activity(Activity::Working {
            job,
            done: self.done,
            total,
        });
    }
}

fn sleep(duration: Duration) {
    let deadline = Instant::now() + duration;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if left.is_zero() {
            break;
        }
        activity::wait_for_change(left);
    }
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
}

fn current_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}
