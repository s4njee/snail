//! Snail's UI-agnostic core.
//!
//! Store (SQLite + FTS5), MIME parse/build, threading, recurrence, PGP, the four provider clients,
//! HTML sanitize + DOM. No UI, no GPUI (plan.md §2).

pub mod activity;
pub mod archive;
pub mod atomic_file;
pub mod cache;
pub mod calendar;
pub mod compose;
pub mod contacts;
pub mod diagnostics;
pub mod disk;
pub mod feeds;
pub mod filters;
pub mod fixture;
pub mod html;
pub mod ical;
pub mod labels;
pub mod mailto;
pub mod meeting;
pub mod mime;
pub mod months;
pub mod newsletter;
pub mod paths;
pub mod pgp;
pub mod pgp_mime;
pub mod privacy;
pub mod providers;
pub mod proxy;
pub mod quickadd;
pub mod receipt;
pub mod release;
pub mod reminder_filter;
pub mod reminder_sync;
pub mod reminders;
pub mod settings;
pub mod sieve;
pub mod smime_mime;
pub mod store;
pub mod tags;
pub mod triage;
pub mod webfont;
pub mod wipe;
pub mod wkd;
