//! Snail's UI-agnostic services.
//!
//! Sync scheduling, account/secret storage, settings, notifications, the `Hub<T>` event bus and
//! attachment/temp-file handling (plan.md §2).

pub mod auth;
pub mod caldav_account;
pub mod calendar_subscriptions;
pub mod calendar_sync;
pub mod feeds;
pub mod icloud_account;
pub mod icloud_imap;
pub mod icloud_mail;
pub mod imap;
pub mod network;
pub mod outbox;
pub mod pgp;
pub mod reminders;
pub mod scheduler;
pub mod secrets;
pub mod smtp;
pub mod sync;
