//! Compression activity (backlog E26): what compression is doing, for the archiver icon and the
//! Compression window, and the controls that say how hard background compression may work.
//!
//! Producers (the cache's inline writes, the object migration, the archive job) [`publish`]
//! typed [`CompressionEvent`]s into a process-wide ring of the last [`LOG_CAPACITY`] lines. A
//! publish is an O(1) push under a lock that a reader holds only to copy the lines it has not
//! seen, so a slow or closed window never slows compression. When the ring is full the oldest
//! line goes. The ring lives in memory only and holds no subjects or addresses: the window looks
//! those up by hash when it shows a line (E26.7).
//!
//! [`Control`] is the user's choice (pause, CPU use, on battery), set by the app and read by the
//! background worker between objects. [`Status`] is what the worker is doing now.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Lines kept for the Compression window.
pub const LOG_CAPACITY: usize = 2000;

/// The job a line belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Job {
    /// Mail and other objects stored as they arrive.
    New,
    /// Objects from before compression, rewritten in the background (E20.7).
    Migrate,
    /// A settled month packed (E23).
    Pack,
    /// A month's packs merged or cleaned of deleted mail (E23.6).
    Compact,
    /// Packs rewritten for a new compression setting (E23.8).
    Recompress,
    /// Pauses, resumes, settings changes and errors.
    Control,
}

impl Job {
    pub const ALL: [Job; 6] = [
        Job::New,
        Job::Migrate,
        Job::Pack,
        Job::Compact,
        Job::Recompress,
        Job::Control,
    ];

    /// The log's job column.
    pub fn label(self) -> &'static str {
        match self {
            Job::New => "new",
            Job::Migrate => "migrate",
            Job::Pack => "pack",
            Job::Compact => "compact",
            Job::Recompress => "recompress",
            Job::Control => "control",
        }
    }

    /// What the job is, for the window's header and the icon's tooltip.
    pub fn describe(self) -> &'static str {
        match self {
            Job::New => "Storing new mail",
            Job::Migrate => "Compressing older stored objects",
            Job::Pack => "Packing settled months",
            Job::Compact => "Compacting monthly packs",
            Job::Recompress => "Recompressing monthly packs",
            Job::Control => "Idle",
        }
    }
}

/// How an object was stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Compressed,
    /// Compression would not have made it smaller, so it is stored as it is.
    Raw,
    /// Its bytes did not match its hash; left as is.
    Damaged,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    /// One object (a message original, an attachment, a picture).
    Object {
        hash: String,
        original: u64,
        stored: u64,
        /// "zstd 9".
        codec: String,
        micros: u64,
        outcome: Outcome,
    },
    /// One account-month packed or rewritten.
    Month {
        account_id: i64,
        month: String,
        messages: u64,
        original: u64,
        stored: u64,
        codec: String,
        micros: u64,
    },
    /// A pause, resume, settings change or error, in plain words, without subjects.
    Note { text: String, error: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompressionEvent {
    /// Increases by one per line, across drops: the window asks for lines after the last it has.
    pub seq: u64,
    /// Unix seconds.
    pub at: i64,
    pub job: Job,
    pub kind: EventKind,
}

impl CompressionEvent {
    pub fn is_error(&self) -> bool {
        match &self.kind {
            EventKind::Object { outcome, .. } => *outcome == Outcome::Damaged,
            EventKind::Note { error, .. } => *error,
            EventKind::Month { .. } => false,
        }
    }
}

/// A bounded ring of lines that drops the oldest when full.
#[derive(Debug)]
pub struct Ring {
    capacity: usize,
    events: VecDeque<CompressionEvent>,
    next_seq: u64,
}

impl Ring {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            events: VecDeque::new(),
            next_seq: 1,
        }
    }

    pub fn push(&mut self, at: i64, job: Job, kind: EventKind) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.events.len() == self.capacity {
            self.events.pop_front();
        }
        self.events
            .push_back(CompressionEvent { seq, at, job, kind });
        seq
    }

    /// Lines newer than `seq`, oldest first.
    pub fn after(&self, seq: u64) -> Vec<CompressionEvent> {
        let start = self.events.partition_point(|event| event.seq <= seq);
        self.events.range(start..).cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

static LOG: Mutex<Ring> = Mutex::new(Ring::new(LOG_CAPACITY));

/// Totals since launch, from published lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionTotals {
    pub objects: u64,
    pub original: u64,
    pub stored: u64,
}

/// What background compression is doing now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Idle,
    Working {
        job: Job,
        done: u64,
        /// `None` when the total is not known up front (the object migration walks the store).
        total: Option<u64>,
    },
    Paused(PauseReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    User,
    /// Free space under E20's floor.
    LowDisk,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub activity: Activity,
    /// The latest problem this session (a damaged object, a failed step), in plain words.
    pub problem: Option<String>,
    pub session: SessionTotals,
    /// Running at Low because the computer is on battery.
    pub on_battery: bool,
}

static STATUS: Mutex<Status> = Mutex::new(Status {
    activity: Activity::Idle,
    problem: None,
    session: SessionTotals {
        objects: 0,
        original: 0,
        stored: 0,
    },
    on_battery: false,
});

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Add a line. Never waits on a reader for longer than an O(1) push.
pub fn publish(job: Job, kind: EventKind) {
    {
        let mut status = STATUS.lock().unwrap_or_else(|error| error.into_inner());
        match &kind {
            EventKind::Object {
                original,
                stored,
                outcome,
                ..
            } if *outcome != Outcome::Damaged => {
                status.session.objects += 1;
                status.session.original += original;
                status.session.stored += stored;
            }
            EventKind::Object { hash, .. } => {
                status.problem = Some(format!(
                    "Stored object {} does not match its fingerprint.",
                    short_hash(hash)
                ));
            }
            EventKind::Month {
                messages,
                original,
                stored,
                ..
            } => {
                status.session.objects += messages;
                status.session.original += original;
                status.session.stored += stored;
            }
            EventKind::Note { text, error: true } => status.problem = Some(text.clone()),
            _ => {}
        }
    }
    LOG.lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(now(), job, kind);
}

/// A note line: a pause, a resume, a settings change, or an error (which also reaches the
/// diagnostic log, as it has no subject in it).
pub fn note(text: impl Into<String>, error: bool) {
    let text = text.into();
    if error {
        log::warn!("compression: {text}");
    }
    publish(Job::Control, EventKind::Note { text, error });
}

/// Lines newer than `seq`, oldest first (up to [`LOG_CAPACITY`]).
pub fn events_after(seq: u64) -> Vec<CompressionEvent> {
    LOG.lock()
        .unwrap_or_else(|error| error.into_inner())
        .after(seq)
}

pub fn status() -> Status {
    STATUS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

pub fn set_activity(activity: Activity) {
    STATUS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .activity = activity;
}

pub fn set_on_battery(on_battery: bool) {
    STATUS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .on_battery = on_battery;
}

/// "7f3a…c1".
pub fn short_hash(hash: &str) -> String {
    if hash.len() < 8 {
        return hash.to_string();
    }
    format!("{}…{}", &hash[..4], &hash[hash.len() - 2..])
}

/// How hard background compression may work (E26.5).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CpuUse {
    /// One worker at background priority, at most a quarter of one core on average.
    Low,
    /// One worker at background priority, no duty cycle.
    #[default]
    Balanced,
    /// Half the cores.
    Fast,
    /// Every core.
    Maximum,
}

impl CpuUse {
    pub const ALL: [CpuUse; 4] = [CpuUse::Low, CpuUse::Balanced, CpuUse::Fast, CpuUse::Maximum];

    /// Worker threads for the object migration.
    pub fn workers(self) -> usize {
        let cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        match self {
            CpuUse::Low | CpuUse::Balanced => 1,
            CpuUse::Fast => (cores / 2).max(1),
            CpuUse::Maximum => cores,
        }
    }

    /// The share of one core the duty cycle holds the worker to, if any.
    pub fn share(self) -> Option<f64> {
        match self {
            CpuUse::Low => Some(0.25),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CpuUse::Low => "Low",
            CpuUse::Balanced => "Balanced",
            CpuUse::Fast => "Fast",
            CpuUse::Maximum => "Maximum",
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            CpuUse::Low => 0,
            CpuUse::Balanced => 1,
            CpuUse::Fast => 2,
            CpuUse::Maximum => 3,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            0 => CpuUse::Low,
            2 => CpuUse::Fast,
            3 => CpuUse::Maximum,
            _ => CpuUse::Balanced,
        }
    }
}

/// The user's controls, set by the app and read by the background worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Control {
    pub paused: bool,
    pub cpu: CpuUse,
    /// Drop to Low on battery power.
    pub low_on_battery: bool,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            paused: false,
            cpu: CpuUse::Balanced,
            low_on_battery: true,
        }
    }
}

impl Control {
    /// The level in force: Low on battery when the user asked for that.
    pub fn effective(self, on_battery: bool) -> CpuUse {
        if on_battery && self.low_on_battery {
            CpuUse::Low
        } else {
            self.cpu
        }
    }
}

static PAUSED: AtomicBool = AtomicBool::new(false);
static CPU: AtomicU8 = AtomicU8::new(1);
static LOW_ON_BATTERY: AtomicBool = AtomicBool::new(true);
/// Bumped on every control change, so a sleeping worker wakes at once.
static CHANGES: Mutex<u64> = Mutex::new(0);
static CHANGED: Condvar = Condvar::new();
/// The zstd level cap for inline writes while Low has a backlog to clear (0: none).
static INLINE_CAP: AtomicI32 = AtomicI32::new(0);

pub fn control() -> Control {
    Control {
        paused: PAUSED.load(Ordering::Relaxed),
        cpu: CpuUse::from_u8(CPU.load(Ordering::Relaxed)),
        low_on_battery: LOW_ON_BATTERY.load(Ordering::Relaxed),
    }
}

/// Apply the user's controls now, and wake the worker so it sees them without waiting.
pub fn set_control(control: Control) {
    PAUSED.store(control.paused, Ordering::Relaxed);
    CPU.store(control.cpu.to_u8(), Ordering::Relaxed);
    LOW_ON_BATTERY.store(control.low_on_battery, Ordering::Relaxed);
    let mut changes = CHANGES.lock().unwrap_or_else(|error| error.into_inner());
    *changes += 1;
    CHANGED.notify_all();
}

pub fn paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

/// Sleep up to `timeout`, waking early when the controls change. Returns whether they did.
pub fn wait_for_change(timeout: Duration) -> bool {
    let changes = CHANGES.lock().unwrap_or_else(|error| error.into_inner());
    let seen = *changes;
    let (changes, _) = CHANGED
        .wait_timeout_while(changes, timeout, |changes| *changes == seen)
        .unwrap_or_else(|error| error.into_inner());
    *changes != seen
}

/// Cap the zstd level of mail stored as it arrives (Low with a backlog: level 3), or lift it.
pub fn set_inline_cap(level: Option<i32>) {
    INLINE_CAP.store(level.unwrap_or(0), Ordering::Relaxed);
}

/// The level an inline write uses, given the configured one.
pub fn inline_level(configured: i32) -> i32 {
    match INLINE_CAP.load(Ordering::Relaxed) {
        0 => configured,
        cap => configured.min(cap),
    }
}

/// The CPU time this thread has used. Falls back to wall time where the platform has no
/// per-thread clock, which over-counts and so errs towards less CPU.
pub fn thread_cpu_time() -> Duration {
    #[cfg(unix)]
    {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid, writable timespec for the duration of the call.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) } == 0 {
            return Duration::new(time.tv_sec as u64, time.tv_nsec as u32);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the pseudo-handle is always valid; the four FILETIMEs are writable.
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if ok != 0 {
            let ticks = |time: FILETIME| {
                (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
            };
            return Duration::from_nanos((ticks(kernel) + ticks(user)) * 100);
        }
    }
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// Run this thread at background priority: `SCHED_IDLE` on Linux (nice 19 if that is refused),
/// the background QoS class on macOS, background mode on Windows. Best effort.
pub fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    {
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: plain syscalls on the calling thread (0 / gettid) with a valid sched_param.
        unsafe {
            if libc::sched_setscheduler(0, libc::SCHED_IDLE, &param) != 0 {
                libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 19);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: sets the calling thread's own QoS class.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        // SAFETY: the pseudo-handle names the calling thread.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
    }
}

/// How long to rest after a batch that used `cpu` of one core's time, so the average stays at
/// `share`: a batch of `t` at a quarter of a core rests `3t`.
pub fn duty_cycle_rest(cpu: Duration, share: f64) -> Duration {
    if share >= 1.0 || share <= 0.0 {
        return Duration::ZERO;
    }
    cpu.mul_f64(1.0 / share - 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note_kind(text: &str) -> EventKind {
        EventKind::Note {
            text: text.into(),
            error: false,
        }
    }

    #[test]
    fn a_full_ring_drops_the_oldest_lines() {
        let mut ring = Ring::new(3);
        for index in 0..5 {
            ring.push(index, Job::New, note_kind(&index.to_string()));
        }
        assert_eq!(ring.len(), 3);
        let all = ring.after(0);
        assert_eq!(
            all.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
        assert_eq!(ring.after(4).len(), 1);
        assert!(ring.after(5).is_empty());
    }

    #[test]
    fn publishing_without_a_reader_never_blocks_or_grows() {
        let started = Instant::now();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    // Few enough that tests publishing alongside keep their lines.
                    for _ in 0..150 {
                        publish(Job::Control, note_kind("tick"));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(LOG.lock().unwrap().len() <= LOG_CAPACITY);
        assert!(started.elapsed() < Duration::from_secs(5));
        // A reader holding lines it copied does not stop producers.
        let copy = events_after(0);
        publish(Job::Control, note_kind("after"));
        assert!(!events_after(copy.last().unwrap().seq).is_empty());
    }

    #[test]
    fn battery_drops_to_low_only_when_asked() {
        let control = Control {
            paused: false,
            cpu: CpuUse::Maximum,
            low_on_battery: true,
        };
        assert_eq!(control.effective(true), CpuUse::Low);
        assert_eq!(control.effective(false), CpuUse::Maximum);
        let control = Control {
            low_on_battery: false,
            ..control
        };
        assert_eq!(control.effective(true), CpuUse::Maximum);
    }

    #[test]
    fn the_duty_cycle_rests_three_times_the_work_at_a_quarter() {
        assert_eq!(
            duty_cycle_rest(Duration::from_millis(100), 0.25),
            Duration::from_millis(300)
        );
        assert_eq!(
            duty_cycle_rest(Duration::from_millis(100), 1.0),
            Duration::ZERO
        );
        assert_eq!(CpuUse::Low.workers(), 1);
        assert!(CpuUse::Maximum.workers() >= CpuUse::Fast.workers());
    }

    #[test]
    fn thread_cpu_time_advances_with_work() {
        let before = thread_cpu_time();
        let mut x = 0u64;
        for index in 0..5_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(index);
        }
        std::hint::black_box(x);
        assert!(thread_cpu_time() > before);
    }
}
