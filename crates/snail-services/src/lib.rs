//! Snail's UI-agnostic services.
//!
//! Sync scheduling, account/secret storage, settings, notifications, the `Hub<T>` event bus and
//! attachment/temp-file handling (plan.md §2).

pub mod auth;
pub mod caldav_account;
pub mod calendar_management;
pub mod calendar_subscriptions;
pub mod calendar_sync;
pub mod contacts;
pub mod drafts;
pub mod feed_service;
pub mod feed_sync;
pub mod feeds;
pub mod hygiene;
pub mod icloud_account;
pub mod icloud_imap;
pub mod icloud_mail;
pub mod imap;
pub mod imap_account;
mod mail_discovery;
pub mod mail_import;
pub mod mailboxes;
pub mod managesieve;
pub mod microsoft;
pub mod network;
pub mod outbox;
pub mod pgp;
pub mod pinned_tls;
pub mod reminders;
pub mod remote_search;
pub mod scheduler;
pub mod secrets;
pub mod smime;
pub mod smtp;
pub mod sync;
pub mod system_search;

pub mod task_sync;
mod tcp;
pub mod thunderbird;
pub mod transfer;
