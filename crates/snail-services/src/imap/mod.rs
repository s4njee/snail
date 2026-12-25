//! IMAP mail for iCloud (plan.md E4.10–E4.21): connections, folder sync, triage push and IDLE.
//! [`crate::icloud_mail`] puts them together into an account that syncs like a Gmail one.

pub mod folder;
pub mod gmail;
pub mod idle;
pub mod ops;
pub mod session;

pub use folder::{Folder, FolderReport, sync_folder};
pub use idle::{IdleEvent, IdleWatcher};
pub use session::{
    Backoff, Capabilities, Connection, ConnectionBudget, ImapConfig, ImapError, ImapErrorKind,
    ImapResult, Security,
};
