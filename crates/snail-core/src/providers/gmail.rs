//! Gmail-over-REST: the pieces that are pure logic and worth testing without a network (E4.4–E4.9).
//!
//! The live calls live behind `MailProvider`; here are the URL shapes, the history parsing, the
//! cursor discipline, and the error classification that decide what the syncer does next.

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod catch_up;
pub use catch_up::CatchUp;

use crate::labels::MailboxKind;

/// Google silently disables compression without the literal string `gzip` in the User-Agent (E4.9).
pub const USER_AGENT: &str = "snail/0.1 (gzip) (gmail)";

const BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";

pub fn profile_url() -> String {
    format!("{BASE}/profile")
}

/// One **unfiltered** history stream per account: never pass `labelId` (E4.5).
pub fn history_url(start_history_id: u64, page_token: Option<&str>) -> String {
    let mut url = format!("{BASE}/history?startHistoryId={start_history_id}&maxResults=500");
    if let Some(token) = page_token {
        url.push_str("&pageToken=");
        url.push_str(token);
    }
    url
}

pub fn message_raw_url(message_id: &str) -> String {
    format!("{BASE}/messages/{message_id}?format=raw")
}

pub fn modify_url(message_id: &str) -> String {
    format!("{BASE}/messages/{message_id}/modify")
}

pub fn send_url() -> String {
    format!("{BASE}/messages/send")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordKind {
    Added(String),
    Deleted(String),
    LabelsAdded { id: String, labels: Vec<String> },
    LabelsRemoved { id: String, labels: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryRecord {
    pub history_id: u64,
    pub kind: RecordKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryPage {
    pub records: Vec<HistoryRecord>,
    /// `max(History.id)` across the records in **this** page, when there are any.
    pub page_max_id: Option<u64>,
    /// The mailbox head at request time — only a cursor when `history[]` came back empty (E4.4).
    pub top_history_id: Option<u64>,
    pub next_page_token: Option<String>,
}

/// Parse a `history.list` response, keeping the record ids needed for the cursor discipline.
pub fn parse_history(json: &Value) -> HistoryPage {
    let mut records = Vec::new();
    let mut page_max_id: Option<u64> = None;

    for entry in json
        .get("history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let history_id = entry
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<u64>().ok())
            .unwrap_or(0);
        page_max_id = Some(page_max_id.map_or(history_id, |current: u64| current.max(history_id)));

        let mut push = |kind: RecordKind| records.push(HistoryRecord { history_id, kind });
        for message in array(&entry, "messages") {
            if let Some(id) = message.get("id").and_then(Value::as_str) {
                push(RecordKind::Added(id.to_string()));
            }
        }
        // `messagesDeleted` is a permanent expunge only — trash arrives as a TRASH label change.
        for message in array(&entry, "messagesDeleted") {
            if let Some(id) = message
                .get("message")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
            {
                push(RecordKind::Deleted(id.to_string()));
            }
        }
        for message in array(&entry, "labelsAdded") {
            let id = message
                .get("message")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let labels = message
                .get("labelIds")
                .and_then(Value::as_array)
                .map(|values| strings(values))
                .unwrap_or_default();
            push(RecordKind::LabelsAdded {
                id: id.to_string(),
                labels,
            });
        }
        for message in array(&entry, "labelsRemoved") {
            let id = message
                .get("message")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let labels = message
                .get("labelIds")
                .and_then(Value::as_array)
                .map(|values| strings(values))
                .unwrap_or_default();
            push(RecordKind::LabelsRemoved {
                id: id.to_string(),
                labels,
            });
        }
    }

    HistoryPage {
        records,
        page_max_id,
        top_history_id: json
            .get("historyId")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<u64>().ok()),
        next_page_token: json
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// The cursor to commit, and only once the whole chain has been paged (E4.4): prefer the highest
/// `History.id` actually processed; fall back to the top-level `historyId` only when there were no
/// records at all. Committing the top-level id mid-pagination loses changes.
pub fn committed_cursor(page_max_id: Option<u64>, top_history_id: Option<u64>) -> Option<u64> {
    match page_max_id {
        Some(0) | None => top_history_id,
        Some(id) => Some(id),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// 404 from `history.list`, or a 404 mid-pagination: the window slid. Abandon and resync (E4.6).
    HistoryExpired,
    /// Retry with backoff (403 usageLimits, 429, 5xx).
    Retryable,
    /// 403 `domainPolicy`: a Workspace admin blocked the app — terminal, needs its own message (E4.8).
    WorkspaceBlocked,
    /// 401: the token is no longer accepted.
    Auth,
    /// DNS, connect, or transport failure. Unlike provider throttling, this indicates offline.
    Network,
    Other,
}

pub fn classify(status: u16, reason: &str, domain: &str) -> ApiError {
    match status {
        404 => ApiError::HistoryExpired,
        401 => ApiError::Auth,
        429 => ApiError::Retryable,
        403 => match domain {
            "domainPolicy" => ApiError::WorkspaceBlocked,
            "usageLimits" => ApiError::Retryable,
            _ => match reason {
                "rateLimitExceeded" | "userRateLimitExceeded" | "quotaExceeded" => {
                    ApiError::Retryable
                }
                _ => ApiError::Other,
            },
        },
        500..=599 => ApiError::Retryable,
        _ => ApiError::Other,
    }
}

fn array(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn strings(values: &[Value]) -> Vec<String> {
    values
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

// --- The live client (E4.2, E4.3, E4.7) ------------------------------------------------------

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::{Changes, LabelChange, MailProvider, OpOutcome, RawMessage, RemoteOp};
use crate::mime;
use crate::store::{
    HistoryBackfill, HistoryStatus, HistoryStepReport, NewMessage, PauseReason, ProviderRef, Store,
    SyncState,
};

/// Supplies the current access token; refreshed elsewhere (E3.3).
pub trait TokenSource: Send + Sync {
    fn access_token(&self) -> Result<String>;
}

/// A source that never changes, for tests and short-lived commands.
pub struct FixedToken(pub String);

impl TokenSource for FixedToken {
    fn access_token(&self) -> Result<String> {
        Ok(self.0.clone())
    }
}

#[derive(Debug)]
pub struct GmailError {
    pub kind: ApiError,
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for GmailError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Gmail {} ({:?}): {}",
            self.status, self.kind, self.message
        )
    }
}

impl std::error::Error for GmailError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Profile {
    pub email: String,
    pub messages_total: u64,
    pub threads_total: u64,
    /// The mailbox head **at request time** — take this before enumerating (E4.2).
    pub history_id: Option<u64>,
}

pub fn parse_profile(json: &Value) -> Profile {
    Profile {
        email: json
            .get("emailAddress")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        messages_total: json
            .get("messagesTotal")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        threads_total: json
            .get("threadsTotal")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        history_id: json
            .get("historyId")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok()),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageList {
    pub ids: Vec<String>,
    pub next_page_token: Option<String>,
    pub estimate: Option<u64>,
}

pub fn parse_message_list(json: &Value) -> MessageList {
    MessageList {
        ids: json
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| {
                        message
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default(),
        next_page_token: json
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_string),
        estimate: json.get("resultSizeEstimate").and_then(Value::as_u64),
    }
}

/// The backfill window: the owner chose the last 30 days (plan.md §8 open question 3).
pub fn backfill_query(days: u32) -> String {
    format!("newer_than:{days}d")
}

/// Minimal metadata: enough to know a message's thread and labels without paying for a body.
pub fn message_meta_url(id: &str) -> String {
    format!("{BASE}{}", message_meta_path(id))
}

fn message_meta_path(id: &str) -> String {
    format!("/messages/{id}?format=minimal")
}

/// The headers of a message that is not stored locally, for a one-off remote listing (E21.4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteHeader {
    pub id: String,
    pub subject: Option<String>,
    pub from: Option<String>,
    /// `internalDate`, as epoch seconds.
    pub date: Option<i64>,
    pub snippet: Option<String>,
}

/// A remote listing: the first headers, and Gmail's estimate of how many match in all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteListing {
    pub messages: Vec<RemoteHeader>,
    pub estimate: Option<u64>,
}

/// `format=metadata` with only the headers a list row shows: the cheapest per-message read.
pub fn message_headers_url(id: &str) -> String {
    format!(
        "{BASE}/messages/{id}?format=metadata&metadataHeaders=Subject&metadataHeaders=From&fields=id%2CinternalDate%2Cpayload(headers)"
    )
}

pub fn valid_message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn search_page_url(
    query: &str,
    label: Option<&str>,
    include_trash_spam: bool,
    page_token: Option<&str>,
    limit: usize,
) -> String {
    let mut url = url::Url::parse(&format!("{BASE}/messages")).expect("fixed Gmail endpoint");
    let mut pairs = url.query_pairs_mut();
    pairs
        .append_pair("q", query)
        .append_pair("fields", "messages(id),nextPageToken,resultSizeEstimate")
        .append_pair("maxResults", &limit.clamp(1, 500).to_string());
    if let Some(label) = label {
        pairs.append_pair("labelIds", label);
    }
    if include_trash_spam {
        pairs.append_pair("includeSpamTrash", "true");
    }
    if let Some(token) = page_token {
        pairs.append_pair("pageToken", token);
    }
    drop(pairs);
    url.into()
}

pub fn parse_remote_header(json: &Value) -> RemoteHeader {
    let header = |name: &str| {
        json.pointer("/payload/headers")
            .and_then(Value::as_array)
            .and_then(|headers| {
                headers.iter().find(|header| {
                    header
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case(name))
                })
            })
            .and_then(|header| header.get("value"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    RemoteHeader {
        id: json
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        subject: header("Subject"),
        from: header("From"),
        date: json
            .get("internalDate")
            .and_then(Value::as_str)
            .and_then(|millis| millis.parse::<i64>().ok())
            .map(|millis| millis / 1000),
        snippet: json
            .get("snippet")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// A Gmail query for `[after, before)` in epoch seconds. Gmail reads bare dates in its own zone,
/// but takes epoch seconds exactly, so local month boundaries survive the round trip.
pub fn range_query(after: i64, before: i64) -> String {
    format!("after:{after} before:{before}")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageMeta {
    pub id: String,
    pub thread_id: Option<String>,
    pub label_ids: Vec<String>,
}

pub fn parse_message_meta(json: &Value) -> MessageMeta {
    MessageMeta {
        id: json
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        thread_id: json
            .get("threadId")
            .and_then(Value::as_str)
            .map(str::to_string),
        label_ids: json
            .get("labelIds")
            .and_then(Value::as_array)
            .map(|values| strings(values))
            .unwrap_or_default(),
    }
}

/// Gmail's labels → the handoff's five mailboxes (E8.6). Archive is the interesting one: it is
/// "none of the system folders" rather than a label of its own. The rule lives in
/// [`crate::labels::gmail_primary_kind`] now, next to iCloud's, so both agree by construction.
pub fn mailbox_kind_for_labels(labels: &[String]) -> MailboxKind {
    crate::labels::gmail_primary_kind(labels)
}

/// Gmail's `raw` field: standard base64url, occasionally padded.
pub fn encode_raw(raw: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(raw)
}

pub fn decode_raw(encoded: &str) -> Result<Vec<u8>> {
    let cleaned: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let trimmed = cleaned.trim_end_matches('=');
    URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| {
            let standard = trimmed.replace('-', "+").replace('_', "/");
            base64::engine::general_purpose::STANDARD.decode(standard)
        })
        .context("decode Gmail raw")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillReport {
    pub enumerated: usize,
    pub inserted: usize,
    /// The head taken **before** enumeration, committed only after (E4.2).
    pub head_history_id: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillStepReport {
    pub inserted: usize,
    pub processed: usize,
    pub discovered: usize,
    pub complete: bool,
    pub head_history_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct BackfillCursor {
    query: String,
    head_history_id: Option<u64>,
    pending_ids: Vec<String>,
    next_page_token: Option<String>,
    processed: usize,
    discovered: usize,
}

/// What the historical download needs from Gmail, so its state machine can be tested without
/// the network.
pub trait HistorySource {
    /// Gmail's current history id.
    fn head(&self) -> Result<Option<u64>>;
    fn list(&self, query: &str, page_token: Option<&str>) -> Result<MessageList>;
    /// Fetch and store these ids (none of them stored yet); returns how many were inserted.
    fn import(
        &self,
        store: &Store,
        account_id: i64,
        ids: &[String],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize>;
}

impl HistorySource for GmailClient {
    fn head(&self) -> Result<Option<u64>> {
        Ok(self.profile()?.history_id)
    }

    fn list(&self, query: &str, page_token: Option<&str>) -> Result<MessageList> {
        self.list_ids(query, page_token)
    }

    fn import(
        &self,
        store: &Store,
        account_id: i64,
        ids: &[String],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize> {
        self.import_ids(store, account_id, None, ids, progress)
    }
}

/// One durable slice of the historical download: list a page when the last one is used up,
/// fetch up to `limit` of its ids newest first, and save the cursor. A changed `query` starts a
/// fresh enumeration (stored ids are skipped, not fetched again). Paused, complete and failed
/// jobs do nothing until resumed. Low disk (`disk`) pauses before anything is written.
pub fn history_step_with(
    source: &dyn HistorySource,
    store: &Store,
    account_id: i64,
    query: &str,
    limit: usize,
    disk: Option<crate::disk::DiskSpace>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<HistoryStepReport> {
    let now = now_epoch();
    let mut state = match store.history_backfill(account_id)? {
        Some(state) if state.query == query => state,
        _ => HistoryBackfill::fresh(query, now),
    };
    if state.status != HistoryStatus::Running {
        return Ok(HistoryStepReport {
            status: state.status,
            ..Default::default()
        });
    }
    if let Some(disk) = disk.filter(crate::disk::DiskSpace::is_low) {
        state.status = HistoryStatus::Paused;
        state.pause_reason = Some(PauseReason::LowDisk);
        state.last_error = Some(format!(
            "Paused: only {} MB free on this disk; Snail stops below {} MB",
            disk.available / 1_000_000,
            crate::disk::floor_bytes(disk.total) / 1_000_000
        ));
        state.updated_at = Some(now);
        store.set_history_backfill(account_id, &state)?;
        return Ok(HistoryStepReport {
            status: state.status,
            ..Default::default()
        });
    }

    let result = history_slice(source, store, account_id, &mut state, limit, progress);
    state.updated_at = Some(now_epoch());
    match result {
        Ok(inserted) => {
            state.last_error = None;
            if state.exhausted() {
                state.status = HistoryStatus::Complete;
                state.completed_at = state.updated_at;
            }
            store.set_history_backfill(account_id, &state)?;
            Ok(HistoryStepReport {
                inserted,
                more: state.status == HistoryStatus::Running,
                status: state.status,
            })
        }
        Err(error) => {
            match error.downcast_ref::<GmailError>().map(|error| error.kind) {
                // A page token Gmail no longer honours: list again from the top. Stored mail is
                // skipped, so this costs list calls, not downloads.
                Some(ApiError::HistoryExpired) if state.listed && state.pending_ids.is_empty() => {
                    state.listed = false;
                    state.next_page_token = None;
                }
                Some(ApiError::WorkspaceBlocked | ApiError::Other) => {
                    state.status = HistoryStatus::Failed;
                }
                _ => {}
            }
            state.last_error = Some(format!("{error:#}"));
            store.set_history_backfill(account_id, &state)?;
            Err(error)
        }
    }
}

fn history_slice(
    source: &dyn HistorySource,
    store: &Store,
    account_id: i64,
    state: &mut HistoryBackfill,
    limit: usize,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<usize> {
    if !state.listed {
        let head = source.head()?;
        let page = source.list(&state.query, None)?;
        state.head_history_id = state.head_history_id.or(head);
        state.estimate = page.estimate;
        state.discovered += page.ids.len() as u64;
        state.pending_ids = page.ids;
        state.next_page_token = page.next_page_token;
        state.listed = true;
    } else if state.pending_ids.is_empty()
        && let Some(token) = state.next_page_token.clone()
    {
        let page = source.list(&state.query, Some(&token))?;
        state.discovered += page.ids.len() as u64;
        state.pending_ids = page.ids;
        state.next_page_token = page.next_page_token;
    }

    let take = limit.max(1).min(state.pending_ids.len());
    let ids = state.pending_ids[..take].to_vec();
    let mut wanted = Vec::with_capacity(ids.len());
    for id in &ids {
        if !wanted.contains(id) && !store.gmail_message_exists(account_id, id)? {
            wanted.push(id.clone());
        }
    }
    let skipped = (take - wanted.len()) as u64;
    let base = state.processed + skipped;
    let total = state.total();
    let inserted = source.import(store, account_id, &wanted, &mut |done, _| {
        progress((base + done as u64) as usize, total as usize)
    })?;
    for id in &wanted {
        match store.gmail_raw_hash(account_id, id)? {
            Some(hash) => {
                state.downloaded += 1;
                if let Ok(stat) = crate::cache::object_stat(&store.cache().path(&hash)) {
                    state.logical_bytes += stat.logical;
                    state.physical_bytes += stat.physical;
                }
            }
            None => state.vanished += 1,
        }
    }
    state.skipped += skipped;
    state.processed += take as u64;
    state.pending_ids.drain(..take);
    progress(state.processed as usize, state.total() as usize);
    Ok(inserted)
}

/// Gmail's per-user budget under the quota model in force since 2026-05-01 (plan.md §6.5).
pub const USER_UNITS_PER_MINUTE: f64 = 6_000.0;

const MAX_RETRIES: usize = 7;
const RETRY_CAP: Duration = Duration::from_secs(32);

/// What a call costs against the per-user quota (plan.md §6.5). Unknown calls are charged like a
/// message fetch rather than for free.
pub fn quota_cost(method: &str, url: &str) -> f64 {
    let path = url.split('?').next().unwrap_or(url);
    if path.ends_with("/profile") {
        1.0
    } else if path.ends_with("/history") {
        2.0
    } else if path.ends_with("/messages/send") {
        100.0
    } else if path.ends_with("/modify") || (path.ends_with("/messages") && method == "GET") {
        5.0
    } else if path.contains("/threads/") {
        40.0
    } else {
        20.0
    }
}

/// A token bucket over quota units, shared by every request (and every fetch thread) of one
/// client. The rate is a fraction of Google's limit, leaving headroom for the user's other Gmail
/// clients; the burst is a tenth of a minute's budget, so a minute can never exceed it.
pub struct QuotaLimiter {
    per_second: f64,
    burst: f64,
    state: std::sync::Mutex<LimiterState>,
}

struct LimiterState {
    tokens: f64,
    at: std::time::Instant,
    paused_until: Option<std::time::Instant>,
}

impl QuotaLimiter {
    pub fn new(units_per_minute: f64) -> Self {
        let burst = units_per_minute / 10.0;
        Self {
            per_second: units_per_minute / 60.0,
            burst,
            state: std::sync::Mutex::new(LimiterState {
                tokens: burst,
                at: std::time::Instant::now(),
                paused_until: None,
            }),
        }
    }

    /// How long a request of `cost` must wait at `now`; zero means it was admitted and charged.
    fn reserve(&self, cost: f64, now: std::time::Instant) -> Duration {
        let mut state = self.state.lock().unwrap();
        if let Some(until) = state.paused_until {
            if now < until {
                return until - now;
            }
            state.paused_until = None;
            // After a throttle, start from empty rather than a full burst.
            state.tokens = 0.0;
            state.at = now;
        }
        let elapsed = now.saturating_duration_since(state.at).as_secs_f64();
        state.tokens = (state.tokens + elapsed * self.per_second).min(self.burst);
        state.at = now;
        let cost = cost.min(self.burst);
        // A hair of tolerance: refilling exactly one wait's worth can land a rounding error short.
        if state.tokens + 1e-6 >= cost {
            state.tokens = (state.tokens - cost).max(0.0);
            Duration::ZERO
        } else {
            // Never zero here, or a caller would take "wait nothing" for "admitted".
            Duration::from_secs_f64((cost - state.tokens) / self.per_second)
                .max(Duration::from_millis(1))
        }
    }

    /// Block until `cost` units are available, then spend them.
    pub fn acquire(&self, cost: f64) {
        loop {
            let wait = self.reserve(cost, std::time::Instant::now());
            if wait.is_zero() {
                return;
            }
            std::thread::sleep(wait);
        }
    }

    /// Google said stop: hold every request for `delay`.
    pub fn pause(&self, delay: Duration) {
        let mut state = self.state.lock().unwrap();
        let until = std::time::Instant::now() + delay;
        state.paused_until = Some(
            state
                .paused_until
                .map_or(until, |current| current.max(until)),
        );
    }
}

pub struct GmailClient {
    http: reqwest::blocking::Client,
    tokens: Arc<dyn TokenSource>,
    quota: QuotaLimiter,
    concurrency: std::sync::Mutex<AdaptiveConcurrency>,
    retry_seed: u64,
    #[cfg(test)]
    test_base: Option<String>,
}

static NEXT_RETRY_SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct AdaptiveConcurrency {
    current: usize,
    clean_batches: u8,
}

impl Default for AdaptiveConcurrency {
    fn default() -> Self {
        Self {
            current: FETCH_BATCH,
            clean_batches: 0,
        }
    }
}

impl AdaptiveConcurrency {
    fn throttled(&mut self) {
        self.current = (self.current / 2).max(1);
        self.clean_batches = 0;
    }

    fn clean_batch(&mut self) {
        self.clean_batches = self.clean_batches.saturating_add(1);
        if self.clean_batches >= 3 && self.current < MAX_FETCH_CONCURRENCY {
            self.current += 1;
            self.clean_batches = 0;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GmailLabel {
    pub id: String,
    pub name: String,
    pub user: bool,
}

fn parse_label_result(value: &mut Value) -> Result<GmailLabel> {
    Ok(GmailLabel {
        id: value
            .get("id")
            .and_then(Value::as_str)
            .context("Gmail returned no label id")?
            .into(),
        name: value
            .get("name")
            .and_then(Value::as_str)
            .context("Gmail returned no label name")?
            .into(),
        user: value.get("type").and_then(Value::as_str) != Some("system"),
    })
}

pub fn parse_labels(json: &Value) -> Vec<GmailLabel> {
    json.get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|label| {
            Some(GmailLabel {
                id: label.get("id")?.as_str()?.to_string(),
                name: label.get("name")?.as_str()?.to_string(),
                user: label.get("type").and_then(Value::as_str) == Some("user"),
            })
        })
        .collect()
}

impl GmailClient {
    pub fn remote_drafts(&self) -> Result<Vec<crate::store::RemoteDraft>> {
        let mut result = Vec::new();
        let mut token = None::<String>;
        let mut pages = std::collections::HashSet::new();
        loop {
            let mut url = self.draft_url(None)?;
            url.query_pairs_mut().append_pair("maxResults", "500");
            if let Some(token) = &token {
                url.query_pairs_mut().append_pair("pageToken", token);
            }
            let page = self.get_json(url.as_str())?;
            anyhow::ensure!(
                page.is_object() && page.get("drafts").is_none_or(Value::is_array),
                "Gmail returned an invalid draft list"
            );
            for value in page["drafts"].as_array().into_iter().flatten() {
                result.push(draft_descriptor(value)?);
            }
            let next = page["nextPageToken"]
                .as_str()
                .filter(|token| !token.is_empty())
                .map(str::to_string);
            anyhow::ensure!(
                next.as_ref()
                    .is_none_or(|token| pages.insert(token.clone())),
                "Gmail draft pagination stalled"
            );
            if next.is_none() {
                return Ok(result);
            }
            token = next;
        }
    }

    pub fn remote_draft_raw(&self, draft: &crate::store::RemoteDraft) -> Result<Vec<u8>> {
        let url = self.draft_url(Some(&draft.id))?;
        let json = self.get_json(&format!("{url}?format=raw"))?;
        anyhow::ensure!(
            draft_descriptor(&json)? == *draft,
            "Gmail draft changed during sync"
        );
        let (_, raw) = parse_raw_message(&json["message"])?;
        Ok(raw)
    }

    pub fn put_remote_draft(
        &self,
        existing: Option<&crate::store::RemoteDraft>,
        raw: &[u8],
    ) -> Result<crate::store::RemoteDraft> {
        if let Some(draft) = existing {
            self.verify_remote_draft(draft)?;
        }
        // Gmail can reserialize header whitespace. A marker lets us recover an accepted request
        // even when the HTTP response was lost and the returned octets aren't identical.
        let mut wire = format!(
            "X-Snail-Draft-Revision: {}\r\n",
            crate::cache::hash_bytes(raw)
        )
        .into_bytes();
        wire.extend_from_slice(raw);
        let payload = serde_json::json!({"message":{"raw":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(wire)}});
        let method = if existing.is_some() {
            reqwest::Method::PUT
        } else {
            reqwest::Method::POST
        };
        let response = self.mutate_draft(
            method,
            existing.map(|draft| draft.id.as_str()),
            Some(payload),
        )?;
        draft_descriptor(&response)
    }

    pub fn delete_remote_draft(&self, draft: &crate::store::RemoteDraft) -> Result<()> {
        self.verify_remote_draft(draft)?;
        self.mutate_draft(reqwest::Method::DELETE, Some(&draft.id), None)?;
        Ok(())
    }

    fn verify_remote_draft(&self, draft: &crate::store::RemoteDraft) -> Result<()> {
        let url = self.draft_url(Some(&draft.id))?;
        let json = self.get_json(&format!("{url}?format=minimal"))?;
        anyhow::ensure!(
            draft_descriptor(&json)? == *draft,
            "Gmail draft changed during sync"
        );
        Ok(())
    }

    fn mutate_draft(
        &self,
        method: reqwest::Method,
        id: Option<&str>,
        body: Option<Value>,
    ) -> Result<Value> {
        let url = self.draft_url(id)?;
        self.quota
            .acquire(quota_cost(method.as_str(), url.as_str()));
        let token = self.tokens.access_token()?;
        let mut request = self
            .http
            .request(method, url)
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        if let Some(body) = body {
            request = request.json(&body);
        }
        // Don't replay creates automatically after losing the response. A subsequent sync
        // first lists and reads unknown drafts, where the exact revision can be recognized.
        let response = request.send().map_err(|error| GmailError {
            kind: ApiError::Network,
            status: 0,
            message: error.to_string(),
        })?;
        Ok(read_json(response)?)
    }

    fn draft_url(&self, id: Option<&str>) -> Result<reqwest::Url> {
        let base = self.base();
        let mut url = reqwest::Url::parse(&format!("{base}/drafts"))?;
        if let Some(id) = id {
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Invalid Gmail draft URL"))?
                .push(id);
        }
        Ok(url)
    }

    fn base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.test_base {
            return base;
        }
        BASE
    }
    pub fn new(tokens: Arc<dyn TokenSource>) -> Result<Self> {
        let http = crate::proxy::http()
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            tokens,
            quota: QuotaLimiter::new(USER_UNITS_PER_MINUTE * 0.9),
            concurrency: std::sync::Mutex::new(AdaptiveConcurrency::default()),
            retry_seed: NEXT_RETRY_SEED.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            #[cfg(test)]
            test_base: None,
        })
    }

    fn get(&self, url: &str) -> Result<reqwest::blocking::RequestBuilder, GmailError> {
        let token = self.tokens.access_token().map_err(|error| GmailError {
            kind: ApiError::Auth,
            status: 0,
            message: error.to_string(),
        })?;
        Ok(self
            .http
            .get(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .header(reqwest::header::USER_AGENT, USER_AGENT))
    }

    fn get_json(&self, url: &str) -> Result<Value, GmailError> {
        let cost = quota_cost("GET", url);
        self.with_retry(|| {
            self.quota.acquire(cost);
            self.get_json_once(url)
        })
    }

    fn get_json_once(&self, url: &str) -> Result<Value, GmailError> {
        let response = self.get(url)?.send().map_err(|error| GmailError {
            kind: ApiError::Network,
            status: 0,
            message: error.to_string(),
        })?;
        read_json(response)
    }

    fn post_json(&self, url: &str, body: Value) -> Result<Value, GmailError> {
        let cost = quota_cost("POST", url);
        self.with_retry(|| {
            self.quota.acquire(cost);
            self.post_json_once(url, body.clone())
        })
    }

    fn post_json_once(&self, url: &str, body: Value) -> Result<Value, GmailError> {
        let token = self.tokens.access_token().map_err(|error| GmailError {
            kind: ApiError::Auth,
            status: 0,
            message: error.to_string(),
        })?;
        let response = self
            .http
            .post(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .json(&body)
            .send()
            .map_err(|error| GmailError {
                kind: ApiError::Network,
                status: 0,
                message: error.to_string(),
            })?;
        read_json(response)
    }

    /// One attempt to send. Sets `uncertain` when the message may have gone although this fails:
    /// Gmail had all of it, and then the connection or Gmail itself broke.
    fn send_once(
        &self,
        url: &str,
        body: &Value,
        uncertain: &std::cell::Cell<bool>,
    ) -> Result<(), GmailError> {
        let token = self.tokens.access_token().map_err(|error| GmailError {
            kind: ApiError::Auth,
            status: 0,
            message: error.to_string(),
        })?;
        let response = self
            .http
            .post(url)
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .json(body)
            .send()
            .map_err(|error| {
                uncertain.set(!error.is_connect() && !error.is_builder());
                GmailError {
                    kind: ApiError::Network,
                    status: 0,
                    message: error.to_string(),
                }
            })?;
        let status = response.status();
        // The answer's body does not matter: a lost one must not cause a second send.
        if status.is_success() {
            return Ok(());
        }
        if status.is_server_error() {
            uncertain.set(true);
            return Err(GmailError {
                kind: ApiError::Other,
                status: status.as_u16(),
                message: format!("Gmail had a problem while sending ({status})"),
            });
        }
        read_json(response).map(|_| ())
    }

    /// Retry only the retryable class — 403 `usageLimits`, 429, 5xx (E4.8). Terminal errors
    /// (`domainPolicy`, auth) return at once. The quota is per user **per minute** and shared with
    /// the user's phone, so a throttle pauses *every* request on this client, not just the one
    /// that hit it — otherwise parallel fetches retry in lockstep and keep the window full (E16.4).
    fn with_retry<T>(
        &self,
        mut attempt_fn: impl FnMut() -> Result<T, GmailError>,
    ) -> Result<T, GmailError> {
        let mut last: Option<GmailError> = None;
        for attempt in 0..MAX_RETRIES {
            match attempt_fn() {
                Ok(value) => return Ok(value),
                Err(error) if error.kind == ApiError::Retryable && attempt + 1 < MAX_RETRIES => {
                    if error.status == 429 {
                        self.concurrency.lock().unwrap().throttled();
                    }
                    let delay = gmail_retry_delay_with_seed(
                        attempt as u8 + 1,
                        error.status,
                        self.retry_seed,
                    );
                    log::warn!("Gmail throttled ({}); pausing {:?}", error.message, delay);
                    self.quota.pause(delay);
                    last = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or(GmailError {
            kind: ApiError::Retryable,
            status: 0,
            message: "exhausted retries".into(),
        }))
    }

    /// Current per-account fetch parallelism. A concurrency 429 halves it immediately; clean
    /// batches recover one slot at a time up to five.
    pub fn fetch_concurrency(&self) -> usize {
        self.concurrency.lock().unwrap().current
    }

    pub fn profile(&self) -> Result<Profile> {
        let json = self.get_json(&profile_url())?;
        Ok(parse_profile(&json))
    }

    pub fn labels(&self) -> Result<Vec<GmailLabel>> {
        let json = self.get_json(&format!("{}/labels", self.base()))?;
        Ok(parse_labels(&json))
    }

    pub fn create_label(&self, name: &str) -> Result<GmailLabel> {
        let mut response = self.post_json(
            &format!("{BASE}/labels"),
            serde_json::json!({ "name": name }),
        )?;
        parse_label_result(&mut response)
    }

    /// Explicit, one-sender filter. Uses a separately consented settings token.
    pub fn create_sender_trash_filter(&self, sender: &str) -> Result<String> {
        let (name, domain) = sender
            .split_once('@')
            .context("Enter a full sender address.")?;
        anyhow::ensure!(
            !name.is_empty()
                && !domain.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
                && domain
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)),
            "This sender address cannot be used in a Gmail filter."
        );
        let url = format!("{}/settings/filters", self.base());
        let existing = self.get_json(&url)?;
        anyhow::ensure!(
            existing.is_object() && existing.get("filter").is_none_or(Value::is_array),
            "Gmail returned an invalid filter list."
        );
        anyhow::ensure!(
            !existing["filter"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|filter| filter["criteria"]["from"]
                    .as_str()
                    .is_some_and(|from| from.eq_ignore_ascii_case(sender))
                    && filter["action"]["addLabelIds"]
                        .as_array()
                        .is_some_and(|ids| ids.iter().any(|id| id == "TRASH"))),
            "Gmail already has a matching Trash filter. Manage the existing filter in Gmail."
        );
        self.quota.acquire(quota_cost("POST", &url));
        // A create whose response is lost might still succeed, so don't blindly retry the POST.
        let result = self.post_json_once(
            &url,
            serde_json::json!({
                "criteria": {"from": sender},
                "action": {"addLabelIds": ["TRASH"]}
            }),
        )?;
        Ok(result["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Gmail returned no filter ID")?
            .to_owned())
    }

    /// The addresses this account may send from, as set up in Gmail. `gmail.modify` covers it.
    pub fn send_as(&self) -> Result<Vec<SendAs>> {
        let json = self.get_json(&format!("{}/settings/sendAs", self.base()))?;
        Ok(parse_send_as(&json))
    }

    /// Make a filter in Gmail from `MailFilter::gmail_rule`. Uses a separately consented
    /// settings token, like the sender filter above.
    pub fn create_filter(&self, rule: &Value) -> Result<String> {
        let url = format!("{}/settings/filters", self.base());
        self.quota.acquire(quota_cost("POST", &url));
        // A create whose response is lost might still succeed, so don't blindly retry the POST.
        let result = self.post_json_once(&url, rule.clone())?;
        Ok(result["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Gmail returned no filter ID")?
            .to_owned())
    }

    /// Remove a filter Snail made. One already gone counts as removed.
    pub fn delete_filter(&self, id: &str) -> Result<()> {
        let mut url = reqwest::Url::parse(&format!("{}/settings/filters", self.base()))?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Gmail filter URL"))?
            .push(id);
        self.delete_url(url.as_str())
    }

    pub fn delete_sender_trash_filter(&self, id: &str, sender: &str) -> Result<()> {
        let mut url = reqwest::Url::parse(&format!("{}/settings/filters", self.base()))?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Gmail filter URL"))?
            .push(id);
        let current = match self.get_json(url.as_str()) {
            Ok(current) => current,
            Err(error) if error.status == 404 => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let default_field = |value: &Value| {
            value.is_null()
                || value.as_bool() == Some(false)
                || value.as_i64() == Some(0)
                || value
                    .as_str()
                    .is_some_and(|value| matches!(value, "" | "unspecified"))
                || value.as_array().is_some_and(Vec::is_empty)
        };
        anyhow::ensure!(
            current["criteria"]
                .as_object()
                .is_some_and(|criteria| criteria
                    .iter()
                    .all(|(key, value)| key == "from" || default_field(value))
                    && criteria
                        .get("from")
                        .and_then(Value::as_str)
                        .is_some_and(|from| from.eq_ignore_ascii_case(sender)))
                && current["action"]
                    .as_object()
                    .is_some_and(|action| action.get("addLabelIds")
                        == Some(&serde_json::json!(["TRASH"]))
                        && action
                            .iter()
                            .all(|(key, value)| key == "addLabelIds" || default_field(value))),
            "This filter was changed in Gmail. Manage it in Gmail to avoid deleting a different rule."
        );
        self.delete_url(url.as_str())
    }

    fn delete_url(&self, url: &str) -> Result<()> {
        self.quota.acquire(quota_cost("DELETE", url));
        let token = self.tokens.access_token()?;
        let response = self
            .http
            .delete(url)
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()?;
        // Already removed in Gmail is the desired outcome.
        if response.status().as_u16() != 404 {
            read_json(response)?;
        }
        Ok(())
    }

    pub fn rename_label(&self, id: &str, name: &str) -> Result<GmailLabel> {
        let mut response = self.mutate_label(
            reqwest::Method::PATCH,
            id,
            Some(serde_json::json!({ "name": name })),
        )?;
        parse_label_result(&mut response)
    }

    pub fn delete_label(&self, id: &str) -> Result<()> {
        self.mutate_label(reqwest::Method::DELETE, id, None)?;
        Ok(())
    }

    fn mutate_label(
        &self,
        method: reqwest::Method,
        id: &str,
        body: Option<Value>,
    ) -> Result<Value, GmailError> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(GmailError {
                kind: ApiError::Other,
                status: 0,
                message: "Invalid Gmail label id".into(),
            });
        }
        let token = self.tokens.access_token().map_err(|error| GmailError {
            kind: ApiError::Auth,
            status: 0,
            message: error.to_string(),
        })?;
        let url = format!("{BASE}/labels/{id}");
        self.quota.acquire(quota_cost(method.as_str(), &url));
        let mut request = self
            .http
            .request(method, url)
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().map_err(|error| GmailError {
            kind: ApiError::Network,
            status: 0,
            message: error.to_string(),
        })?;
        read_json(response)
    }

    /// Put a message into the mailbox without sending it, dated by its own Date header.
    pub fn insert_message(&self, raw: &[u8], labels: &[String]) -> Result<()> {
        self.post_json(
            &format!("{BASE}/messages?internalDateSource=dateHeader"),
            serde_json::json!({ "raw": encode_raw(raw), "labelIds": labels }),
        )?;
        Ok(())
    }

    pub fn list_ids(&self, query: &str, page_token: Option<&str>) -> Result<MessageList> {
        let mut url = format!("{BASE}/messages?maxResults=500&q={}", urlencode(query));
        if query.split_ascii_whitespace().any(|term| {
            matches!(
                term.trim_matches(['{', '}']),
                "in:spam" | "in:trash" | "in:anywhere"
            )
        }) {
            url.push_str("&includeSpamTrash=true");
        }
        if let Some(token) = page_token {
            url.push_str("&pageToken=");
            url.push_str(token);
        }
        let json = self.get_json(&url)?;
        Ok(parse_message_list(&json))
    }

    pub fn raw_message(&self, id: &str) -> Result<Vec<u8>> {
        let json = self.get_json(&message_raw_url(id))?;
        let encoded = json
            .get("raw")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("message {id} had no raw field"))?;
        decode_raw(encoded)
    }

    pub fn search_page(
        &self,
        query: &str,
        label: Option<&str>,
        include_trash_spam: bool,
        page_token: Option<&str>,
        limit: usize,
    ) -> Result<MessageList> {
        let url = search_page_url(query, label, include_trash_spam, page_token, limit);
        Ok(parse_message_list(&self.get_json(&url)?))
    }

    pub fn search_header(&self, id: &str) -> Result<Option<RemoteHeader>> {
        anyhow::ensure!(valid_message_id(id), "Invalid Gmail search result.");
        match self.get_json(&message_headers_url(id)) {
            Ok(json) => {
                let header = parse_remote_header(&json);
                anyhow::ensure!(header.id == id, "Gmail returned the wrong search result.");
                Ok(Some(header))
            }
            Err(error) if error.status == 404 => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The first `limit` messages matching `query`, headers only, never stored (E21.4: browsing
    /// a month that is older than the local backfill).
    pub fn remote_headers(&self, query: &str, limit: usize) -> Result<RemoteListing> {
        let list = self.list_ids(query, None)?;
        let mut messages = Vec::new();
        for id in list.ids.iter().take(limit) {
            let json = self.get_json(&message_headers_url(id))?;
            messages.push(parse_remote_header(&json));
        }
        Ok(RemoteListing {
            messages,
            estimate: list.estimate,
        })
    }

    pub fn message_meta(&self, id: &str) -> Result<MessageMeta> {
        let json = self.get_json(&message_meta_url(id))?;
        Ok(parse_message_meta(&json))
    }

    /// A message's raw bytes **and** its thread and labels in one call: `format=raw` carries
    /// `threadId` and `labelIds` too, so a separate `format=minimal` fetch is wasted quota (E4.3).
    pub fn raw_message_with_meta(&self, id: &str) -> Result<(MessageMeta, Vec<u8>), GmailError> {
        let json = self.get_json(&message_raw_url(id))?;
        parse_raw_message(&json).map_err(|error| GmailError {
            kind: ApiError::Other,
            status: 0,
            message: format!("message {id}: {error:#}"),
        })
    }

    /// Backfill the last `days` days, **head first** (E4.2), committing the cursor only after the
    /// whole enumeration succeeds so a crash re-runs from the last committed point (E4.23).
    pub fn backfill(
        &self,
        store: &Store,
        account_id: i64,
        mailbox_id: Option<i64>,
        days: u32,
        limit: usize,
    ) -> Result<BackfillReport> {
        self.backfill_with_progress(store, account_id, mailbox_id, days, limit, &mut |_, _| {})
    }

    /// [`Self::backfill`], reporting `(done, total)` after each batch so the UI can show mail as it
    /// lands rather than after the whole window.
    pub fn backfill_with_progress(
        &self,
        store: &Store,
        account_id: i64,
        mailbox_id: Option<i64>,
        days: u32,
        limit: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<BackfillReport> {
        self.backfill_query_with_progress(
            store,
            account_id,
            mailbox_id,
            &backfill_query(days),
            limit,
            progress,
        )
    }

    /// Backfill a caller-selected Gmail search. Settings uses this for the first pull so disabled
    /// mailbox classes are not downloaded merely because an account was just connected.
    pub fn backfill_query_with_progress(
        &self,
        store: &Store,
        account_id: i64,
        mailbox_id: Option<i64>,
        query: &str,
        limit: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<BackfillReport> {
        // 1. Head before enumerating. Doing it after silently loses changes (E4.2).
        let profile = self.profile()?;
        let head = profile.history_id;

        // 2. Enumerate the window. The list is newest first, so the inbox fills from the top.
        let mut ids = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let page = self.list_ids(query, page_token.as_deref())?;
            ids.extend(page.ids);
            if ids.len() >= limit {
                ids.truncate(limit);
                break;
            }
            match page.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }

        // 3. Fetch, parse, cache and insert.
        let inserted = self.import_ids(store, account_id, mailbox_id, &ids, progress)?;

        // 4. Commit the head only now.
        store.set_sync_state(&SyncState {
            account_id,
            kind: "gmail".into(),
            collection: String::new(),
            history_id: head.map(|id| id as i64),
            last_sync: Some(now_epoch()),
            ..Default::default()
        })?;

        Ok(BackfillReport {
            enumerated: ids.len(),
            inserted,
            head_history_id: head,
        })
    }

    /// Fetch a small, resumable slice of a first sync. The first list page is persisted before
    /// bodies are fetched, so the UI gets new mail within seconds and the rest of a large 30-day
    /// window streams through later passes without losing the head cursor on a crash.
    pub fn backfill_step(
        &self,
        store: &Store,
        account_id: i64,
        mailbox_id: Option<i64>,
        query: &str,
        step_limit: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<BackfillStepReport> {
        let state = store.get_sync_state(account_id, "gmail", "")?;
        let mut cursor = state
            .as_ref()
            .and_then(|state| state.cursor_json.as_deref())
            .and_then(|json| serde_json::from_str::<BackfillCursor>(json).ok())
            .filter(|cursor| cursor.query == query)
            .unwrap_or_else(|| BackfillCursor {
                query: query.to_string(),
                head_history_id: None,
                pending_ids: Vec::new(),
                next_page_token: None,
                processed: 0,
                discovered: 0,
            });

        if cursor.head_history_id.is_none() {
            cursor.head_history_id = self.profile()?.history_id;
            let page = self.list_ids(query, None)?;
            cursor.discovered += page.ids.len();
            cursor.pending_ids = page.ids;
            cursor.next_page_token = page.next_page_token;
        } else if cursor.pending_ids.is_empty()
            && let Some(page_token) = cursor.next_page_token.take()
        {
            let page = self.list_ids(query, Some(&page_token))?;
            cursor.discovered += page.ids.len();
            cursor.pending_ids = page.ids;
            cursor.next_page_token = page.next_page_token;
        }

        let take = step_limit.max(1).min(cursor.pending_ids.len());
        let ids = cursor.pending_ids[..take].to_vec();
        let inserted = self.import_ids(store, account_id, mailbox_id, &ids, &mut |done, _| {
            progress(cursor.processed + done, cursor.discovered)
        })?;
        cursor.pending_ids.drain(..take);
        cursor.processed += take;
        progress(cursor.processed, cursor.discovered);

        let complete = cursor.pending_ids.is_empty() && cursor.next_page_token.is_none();
        let now = now_epoch();
        if complete {
            store.set_sync_state(&SyncState {
                account_id,
                kind: "gmail".into(),
                collection: String::new(),
                history_id: cursor.head_history_id.map(|id| id as i64),
                last_sync: Some(now),
                ..Default::default()
            })?;
        } else {
            store.set_sync_state(&SyncState {
                account_id,
                kind: "gmail".into(),
                collection: String::new(),
                cursor_json: Some(serde_json::to_string(&cursor)?),
                last_sync: Some(now),
                ..Default::default()
            })?;
        }
        Ok(BackfillStepReport {
            inserted,
            processed: cursor.processed,
            discovered: cursor.discovered,
            complete,
            head_history_id: cursor.head_history_id,
        })
    }

    /// One slice of the complete-history download (backlog E20.3, E20.4). Runs only after the
    /// live cursor exists, as its own job with its own state: see [`history_step_with`].
    pub fn history_step(
        &self,
        store: &Store,
        account_id: i64,
        query: &str,
        limit: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<HistoryStepReport> {
        let disk = crate::disk::space(store.cache().root());
        history_step_with(self, store, account_id, query, limit, disk, progress)
    }

    /// Fetch and insert every id not already stored, [`FETCH_BATCH`] at a time in parallel, in
    /// the order given. A message that is gone by the time it is fetched (404) is skipped; any
    /// other failure aborts, so the caller does not commit a cursor past a message it never got.
    pub fn import_ids(
        &self,
        store: &Store,
        account_id: i64,
        mailbox_id: Option<i64>,
        ids: &[String],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize> {
        let mut wanted = Vec::with_capacity(ids.len());
        for id in ids {
            if !wanted.contains(id) && !store.gmail_message_exists(account_id, id)? {
                wanted.push(id.clone());
            }
        }
        let mut inserted = 0;
        let mut done = 0;
        while done < wanted.len() {
            let limit = self.fetch_concurrency().min(wanted.len() - done);
            let batch = &wanted[done..done + limit];
            let fetched: Vec<Result<(MessageMeta, Vec<u8>), GmailError>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = batch
                        .iter()
                        .map(|id| scope.spawn(move || self.raw_message_with_meta(id)))
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle.join().unwrap_or_else(|_| {
                                Err(GmailError {
                                    kind: ApiError::Other,
                                    status: 0,
                                    message: "fetch thread panicked".into(),
                                })
                            })
                        })
                        .collect()
                });
            for (id, result) in batch.iter().zip(fetched) {
                match result {
                    Ok((meta, raw)) => {
                        if import_message(store, account_id, mailbox_id, id, &meta, &raw)? {
                            inserted += 1;
                        }
                    }
                    Err(error) if error.status == 404 => {
                        log::info!("Gmail message {id} vanished before it was fetched; skipping");
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            done += batch.len();
            self.concurrency.lock().unwrap().clean_batch();
            store.recount_account(account_id)?;
            progress(done, wanted.len());
        }
        Ok(inserted)
    }

    /// Apply one history batch to the store (E4.7): fetch what was added, delete what was
    /// deleted, and re-file what was relabelled. The caller commits the cursor afterwards.
    pub fn apply_changes(
        &self,
        store: &Store,
        account_id: i64,
        changes: &Changes,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        let deleted: std::collections::HashSet<&String> = changes.deleted.iter().collect();
        let added: Vec<String> = changes
            .added
            .iter()
            .filter(|id| !deleted.contains(id))
            .cloned()
            .collect();
        report.inserted = self.import_ids(store, account_id, None, &added, progress)?;

        for id in &changes.deleted {
            if store.delete_gmail_message(account_id, id)? {
                report.deleted += 1;
            }
        }

        for change in &changes.labels {
            let Some((message_id, mut labels)) =
                store.gmail_message_labels(account_id, &change.id)?
            else {
                // Not stored (outside the backfill window, or just deleted): nothing to re-file.
                continue;
            };
            // A local change still on its way up wins over whatever the server said before it.
            if store.has_outstanding_ops(message_id)? {
                continue;
            }
            let before = labels.clone();
            merge_labels(&mut labels, &change.added, &change.removed);
            if labels == before {
                continue;
            }
            let kind = mailbox_kind_for_labels(&labels);
            let mailbox = store.ensure_mailbox(account_id, kind.display_name(), kind.as_str())?;
            store.set_gmail_labels(message_id, &labels, mailbox)?;
            report.relabelled += 1;
        }
        store.recount_account(account_id)?;
        Ok(report)
    }
}

/// How many messages are fetched at once. The [`QuotaLimiter`] sets the pace (a raw
/// `messages.get` is 20 units against 6,000 a minute, so about 4.5 a second); four in flight is
/// just enough to hide each request's latency, and stays clear of Gmail's undocumented
/// concurrent-request 429.
pub const FETCH_BATCH: usize = 4;
pub const MAX_FETCH_CONCURRENCY: usize = 5;

/// Exponential provider backoff with bounded jitter. The status participates in the jitter so
/// independent accounts are unlikely to retry in lockstep, while tests remain deterministic.
pub fn gmail_retry_delay(attempt: u8, status: u16) -> Duration {
    gmail_retry_delay_with_seed(attempt, status, 0)
}

fn gmail_retry_delay_with_seed(attempt: u8, status: u16, seed: u64) -> Duration {
    let exponent = u32::from(attempt.min(5));
    let base = Duration::from_secs(2_u64.pow(exponent));
    let jitter_ms = (u64::from(status).wrapping_mul(7919)
        + u64::from(attempt) * 104_729
        + seed.wrapping_mul(65_537))
        % 1001;
    (base + Duration::from_millis(jitter_ms)).min(RETRY_CAP)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub inserted: usize,
    pub deleted: usize,
    pub relabelled: usize,
}

/// Split a `format=raw` response into its metadata and decoded bytes.
pub fn parse_raw_message(json: &Value) -> Result<(MessageMeta, Vec<u8>)> {
    let encoded = json
        .get("raw")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("no raw field"))?;
    Ok((parse_message_meta(json), decode_raw(encoded)?))
}

/// Apply a `labelsAdded` / `labelsRemoved` record to a stored label set, keeping its order.
pub fn merge_labels(labels: &mut Vec<String>, added: &[String], removed: &[String]) {
    labels.retain(|label| !removed.contains(label));
    for label in added {
        if !labels.contains(label) {
            labels.push(label.clone());
        }
    }
}

/// File one fetched message: thread, mailbox from its labels, raw bytes into the cache, row into
/// the store. True when it was new. The local stand-in for a message we sent is replaced by the
/// real one (E7.11), so Sent does not list it twice.
pub fn import_message(
    store: &Store,
    account_id: i64,
    mailbox_id: Option<i64>,
    id: &str,
    meta: &MessageMeta,
    raw: &[u8],
) -> Result<bool> {
    if meta.label_ids.iter().any(|label| label == "DRAFT") {
        // The Drafts API owns these rows, keyed by stable draft ID instead of message ID.
        return Ok(false);
    }
    // Metadata gives the thread and the labels the raw bytes do not carry (E4.7/E8.6).
    let kind = mailbox_kind_for_labels(&meta.label_ids);
    let resolved_mailbox = match mailbox_id {
        Some(id) => id,
        None => store.ensure_mailbox(account_id, kind.display_name(), kind.as_str())?,
    };
    let thread_id = store.ensure_thread(account_id, meta.thread_id.as_deref(), None)?;
    let parsed = mime::parse_raw(raw).with_context(|| format!("parse message {id}"))?;
    if let Some(message_id) = parsed.message_id.as_deref() {
        store.delete_sent_placeholder(account_id, message_id)?;
    }
    let raw_hash = store.cache().put(raw)?;
    let message = NewMessage {
        account_id,
        mailbox_id: Some(resolved_mailbox),
        thread_id: Some(thread_id),
        provider: Some(ProviderRef::Gmail {
            id: id.to_string(),
            thread_id: meta.thread_id.clone(),
            history_id: None,
        }),
        message_id: parsed.message_id,
        in_reply_to: parsed.in_reply_to,
        references: parsed.references,
        subject: parsed.subject,
        from_name: parsed.from_name,
        from_addr: parsed.from_addr,
        to_json: Some(serde_json::to_string(&parsed.to)?),
        date: parsed.date,
        preview: parsed.preview,
        unread: meta.label_ids.iter().any(|label| label == "UNREAD"),
        has_attachments: !parsed.attachments.is_empty(),
        body_text: parsed.plain.map(|plain| crate::mime::search_text(&plain)),
        raw_hash: Some(raw_hash),
        labels_json: Some(serde_json::to_string(&meta.label_ids)?),
        ..Default::default()
    };
    store.insert_message_if_new(&message)
}

fn draft_descriptor(json: &Value) -> Result<crate::store::RemoteDraft> {
    let field = |value: &Value| {
        value
            .as_str()
            .filter(|field| !field.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("Gmail returned an incomplete draft descriptor"))
    };
    Ok(crate::store::RemoteDraft {
        id: field(&json["id"])?,
        version: field(&json["message"]["id"])?,
    })
}

fn urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn read_json(response: reqwest::blocking::Response) -> Result<Value, GmailError> {
    let status = response.status().as_u16();
    let text = response.text().unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let reason = value
            .pointer("/error/errors/0/reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let domain = value
            .pointer("/error/errors/0/domain")
            .and_then(Value::as_str)
            .unwrap_or("");
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or(&text)
            .to_string();
        return Err(GmailError {
            kind: classify(status, reason, domain),
            status,
            message,
        });
    }
    Ok(value)
}

impl MailProvider for GmailClient {
    fn list_changes(&self, cursor: &SyncState) -> Result<Changes> {
        let Some(start) = cursor.history_id else {
            // No cursor yet: the caller must backfill.
            return Ok(Changes {
                full_resync: true,
                ..Default::default()
            });
        };
        let mut changes = Changes::default();
        let mut page_token: Option<String> = None;
        let mut page_max: Option<u64> = None;
        let mut top: Option<u64> = None;
        loop {
            let url = history_url(start as u64, page_token.as_deref());
            let json = match self.get_json(&url) {
                Ok(json) => json,
                // A 404 window is routine, not an error (E4.6).
                Err(error) if error.kind == ApiError::HistoryExpired => {
                    return Ok(Changes {
                        full_resync: true,
                        ..Default::default()
                    });
                }
                Err(error) => return Err(error.into()),
            };
            let page = parse_history(&json);
            if let Some(id) = page.page_max_id {
                page_max = Some(page_max.map_or(id, |current: u64| current.max(id)));
            }
            if page.top_history_id.is_some() {
                top = page.top_history_id.or(top);
            }
            for record in page.records {
                match record.kind {
                    RecordKind::Added(id) => changes.added.push(id),
                    RecordKind::Deleted(id) => changes.deleted.push(id),
                    RecordKind::LabelsAdded { id, labels } => changes.labels.push(LabelChange {
                        id,
                        added: labels,
                        removed: Vec::new(),
                    }),
                    RecordKind::LabelsRemoved { id, labels } => changes.labels.push(LabelChange {
                        id,
                        added: Vec::new(),
                        removed: labels,
                    }),
                }
            }
            match page.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
        changes.next_cursor = committed_cursor(page_max, top).map(|id| id.to_string());
        Ok(changes)
    }

    fn fetch_raw(&self, ids: &[String]) -> Result<Vec<RawMessage>> {
        let mut messages = Vec::with_capacity(ids.len());
        for id in ids {
            messages.push(RawMessage {
                provider_id: id.clone(),
                bytes: self.raw_message(id)?,
            });
        }
        Ok(messages)
    }

    fn apply(&self, ops: &[RemoteOp]) -> Result<Vec<OpOutcome>> {
        let mut outcomes = Vec::with_capacity(ops.len());
        for op in ops {
            let (id, add, remove) = match op {
                // Gmail's archive is "remove INBOX"; trash is a TRASH label (E8.6).
                RemoteOp::Archive { id } => (id.clone(), vec![], vec!["INBOX".to_string()]),
                RemoteOp::Trash { id } => (id.clone(), vec!["TRASH".to_string()], vec![]),
                RemoteOp::MarkRead { id, read } => (
                    id.clone(),
                    if *read {
                        vec![]
                    } else {
                        vec!["UNREAD".to_string()]
                    },
                    if *read {
                        vec!["UNREAD".to_string()]
                    } else {
                        vec![]
                    },
                ),
                RemoteOp::Label { id, add, remove } => (id.clone(), add.clone(), remove.clone()),
                RemoteOp::Move { id, mailbox } => {
                    (id.clone(), vec![mailbox.clone()], vec!["INBOX".to_string()])
                }
                RemoteOp::Send { raw } => {
                    let result = self.send(raw);
                    outcomes.push(OpOutcome {
                        id: "send".into(),
                        ok: result.is_ok(),
                        terminal: false,
                        error: result.err().map(|error| error.to_string()),
                    });
                    continue;
                }
            };
            let result = self.post_json(
                &modify_url(&id),
                serde_json::json!({ "addLabelIds": add, "removeLabelIds": remove }),
            );
            outcomes.push(OpOutcome {
                id,
                ok: result.is_ok(),
                terminal: matches!(
                    result.as_ref().err().map(|error| error.kind),
                    Some(ApiError::Auth) | Some(ApiError::WorkspaceBlocked)
                ),
                error: result.err().map(|error| error.to_string()),
            });
        }
        Ok(outcomes)
    }

    fn send(&self, raw: &[u8]) -> Result<()> {
        let url = format!("{}/messages/send", self.base());
        let body = serde_json::json!({ "raw": encode_raw(raw) });
        let uncertain = std::cell::Cell::new(false);
        let sent = self.with_retry(|| {
            self.quota.acquire(quota_cost("POST", &url));
            self.send_once(&url, &body, &uncertain)
        });
        match sent {
            Err(error) if uncertain.get() => {
                Err(super::UncertainSendError(error.to_string()).into())
            }
            sent => Ok(sent?),
        }
    }

    fn find_sent(&self, raw: &[u8]) -> Result<bool> {
        let Some(id) = crate::mime::parse_raw(raw)?.message_id else {
            return Ok(false);
        };
        let query = format!("in:sent rfc822msgid:{}", id.trim_matches(['<', '>']));
        let url = format!(
            "{}/messages?maxResults=1&q={}",
            self.base(),
            urlencode(&query)
        );
        let found = self.get_json(&url)?;
        Ok(found["messages"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()))
    }
}

/// An address Gmail lets the account send from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendAs {
    pub address: String,
    pub name: Option<String>,
    pub reply_to: Option<String>,
}

/// Addresses still waiting for their owner to confirm them are left out.
fn parse_send_as(json: &Value) -> Vec<SendAs> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    json["sendAs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            row["isPrimary"].as_bool() == Some(true)
                || row["verificationStatus"].as_str() != Some("pending")
        })
        .filter_map(|row| {
            Some(SendAs {
                address: text(&row["sendAsEmail"])?,
                name: text(&row["displayName"]),
                reply_to: text(&row["replyToAddress"]),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn send_as_leaves_out_unconfirmed_addresses() {
        let list = parse_send_as(&json!({"sendAs": [
            {"sendAsEmail": "me@example.com", "displayName": "", "isPrimary": true},
            {"sendAsEmail": "shop@example.com", "displayName": "Shop",
             "replyToAddress": "help@example.com", "verificationStatus": "accepted"},
            {"sendAsEmail": "new@example.com", "verificationStatus": "pending"}
        ]}));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, None);
        assert_eq!(list[1].reply_to.as_deref(), Some("help@example.com"));
        assert!(parse_send_as(&json!({})).is_empty());
    }

    #[test]
    fn sender_filter_creates_trash_rule_and_refuses_to_remove_a_changed_rule() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!(
            "http://{}/gmail/v1/users/me",
            listener.local_addr().unwrap()
        );
        let server = std::thread::spawn(move || {
            let rule = json!({"criteria":{"from":"sender@example.net"},"action":{"addLabelIds":["TRASH"]}});
            let mut created = rule.clone();
            created["id"] = json!("generated-filter");
            let mut changed = created.clone();
            changed["criteria"]["subject"] = json!("changed remotely");
            let path = "/gmail/v1/users/me/settings/filters";
            let id = format!("{path}/generated-filter");
            for (method, target, status, body) in [
                ("GET", path, "200 OK", json!({})),
                ("POST", path, "200 OK", created.clone()),
                ("GET", &id, "200 OK", changed),
                ("GET", &id, "200 OK", created),
                ("DELETE", &id, "204 No Content", Value::Null),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), format!("{method} {target} HTTP/1.1"));
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                if method == "POST" {
                    let mut wire = vec![0; length];
                    reader.read_exact(&mut wire).unwrap();
                    assert_eq!(serde_json::from_slice::<Value>(&wire).unwrap(), rule);
                }
                let body = if status.starts_with("204") {
                    String::new()
                } else {
                    body.to_string()
                };
                write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        let mut client = GmailClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.test_base = Some(origin);
        let id = client
            .create_sender_trash_filter("sender@example.net")
            .unwrap();
        assert_eq!(id, "generated-filter");
        assert!(
            client
                .delete_sender_trash_filter(&id, "sender@example.net")
                .is_err()
        );
        client
            .delete_sender_trash_filter(&id, "sender@example.net")
            .unwrap();
        server.join().unwrap();
    }

    /// A server that gives each request the next answer, or hangs up on it when there is none.
    /// Returns the client for it and the request lines it has seen.
    fn answering(
        answers: Vec<Option<(&'static str, Value)>>,
    ) -> (GmailClient, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = GmailClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.test_base = Some(format!("http://{}", listener.local_addr().unwrap()));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let (mut line, mut length) = (String::new(), 0);
                reader.read_line(&mut line).unwrap();
                requests.lock().unwrap().push(line.trim_end().to_owned());
                while line.trim() != "" {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                if let Some((status, body)) = answer {
                    let body = body.to_string();
                    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            }
        });
        (client, seen)
    }

    fn catch_up_store() -> (Store, i64) {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        (store, account)
    }

    #[test]
    fn catching_up_removes_what_gmail_deleted_and_refiles_the_rest() {
        let (store, account) = catch_up_store();
        for id in ["read", "gone", "unlisted"] {
            let labels = meta(id, &["INBOX", "UNREAD"]);
            let raw = raw(id, &format!("{id}@example.com"));
            import_message(&store, account, None, id, &labels, &raw).unwrap();
        }
        let sent = meta("sent-1", &["SENT"]);
        let sent_raw = raw("Sent", "sent@example.com");
        import_message(&store, account, None, "sent-1", &sent, &sent_raw).unwrap();
        let ok = |value: Value| Some(("200 OK", value));
        // The local stand-in for a sent message is never looked for.
        let answers = vec![
            ok(json!({"messages": [{"id": "new"}], "nextPageToken": "2"})),
            ok(json!({"messages": [{"id": "read"}]})),
            ok(json!({"labels": [
                {"id": "INBOX", "name": "INBOX", "type": "system"},
                {"id": "STARRED", "name": "STARRED", "type": "system"}
            ]})),
            ok(json!({})),
            ok(json!({"messages": [{"id": "read"}]})),
            Some(("404 Not Found", json!({"error": {"message": "gone"}}))),
            ok(json!({"id": "unlisted", "labelIds": ["INBOX"]})),
        ];
        let (client, seen) = answering(answers);
        let report = client.catch_up(&store, account).unwrap();
        assert_eq!((report.applied.deleted, report.applied.relabelled), (1, 1));
        assert!(!report.more);
        assert!(!store.gmail_message_exists(account, "gone").unwrap());
        assert!(store.gmail_message_exists(account, "unlisted").unwrap());
        assert!(store.gmail_message_exists(account, "sent-1").unwrap());
        let (id, labels) = store
            .gmail_message_labels(account, "read")
            .unwrap()
            .unwrap();
        assert_eq!(labels, ["STARRED"]);
        assert_eq!(mailbox_of(&store, id), "Archive");
        let seen = seen.lock().unwrap();
        assert!(seen[1].contains("includeSpamTrash=true&pageToken=2"));
        assert!(seen[3].contains("labelIds=INBOX"));
    }

    /// Any failure part way, a lost connection or a server error, removes nothing.
    #[test]
    fn an_interrupted_catch_up_removes_nothing() {
        let (store, account) = catch_up_store();
        let labels = meta("kept", &["INBOX"]);
        import_message(
            &store,
            account,
            None,
            "kept",
            &labels,
            &raw("Kept", "kept@x"),
        )
        .unwrap();
        let (client, _) = answering(vec![
            Some(("200 OK", json!({}))),
            Some(("200 OK", json!({"labels": []}))),
            Some(("403 Forbidden", json!({"error": {"message": "no"}}))),
        ]);
        assert!(client.catch_up(&store, account).is_err());
        assert!(store.gmail_message_exists(account, "kept").unwrap());
    }

    /// backlogv2 S3.4: only an answer that says Gmail did not take the message leads to another
    /// request.
    #[test]
    fn a_send_whose_answer_is_lost_is_uncertain_and_not_repeated() {
        let raw = raw("Once", "once@example.com");
        let uncertain = |client: &GmailClient| {
            let error = client.send(&raw).unwrap_err();
            error
                .downcast_ref::<crate::providers::UncertainSendError>()
                .is_some()
        };
        let (client, seen) = answering(vec![None]);
        assert!(uncertain(&client));
        assert_eq!(seen.lock().unwrap().len(), 1);

        let (client, seen) = answering(vec![Some(("502 Bad Gateway", json!({})))]);
        assert!(uncertain(&client));
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Expired sign-in, and no server at all: nothing was sent.
        let (client, _) = answering(vec![Some(("401 Unauthorized", json!({})))]);
        assert!(!uncertain(&client));
        let mut client = GmailClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.test_base = Some("http://127.0.0.1:1".into());
        assert!(!uncertain(&client));
    }

    #[test]
    fn a_message_that_may_have_gone_is_looked_for_by_its_id() {
        let raw = raw("Once", "once@example.com");
        let (client, seen) = answering(vec![
            Some(("200 OK", json!({"resultSizeEstimate": 0}))),
            Some(("200 OK", json!({"messages": [{"id": "m1"}]}))),
        ]);
        assert!(!client.find_sent(&raw).unwrap());
        assert!(client.find_sent(&raw).unwrap());
        assert!(seen.lock().unwrap()[0].contains("in%3Asent%20rfc822msgid%3Aonce%40example.com"));
    }

    #[test]
    fn draft_requests_use_the_stable_draft_id_and_the_current_message_version() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let mime = raw("Phone draft", "phone@example.com");
        let base = "/gmail/v1/users/me/drafts";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!(
            "http://{}/gmail/v1/users/me",
            listener.local_addr().unwrap()
        );
        let received = mime.clone();
        let server = std::thread::spawn(move || {
            let revision = |draft: &str, id: &str| json!({"id": draft, "message":{"id": id}});
            let list = [
                (
                    "GET",
                    format!("{base}?maxResults=500"),
                    json!({"drafts":[revision("phone", "v1")],"nextPageToken":"next page"}),
                ),
                (
                    "GET",
                    format!("{base}?maxResults=500&pageToken=next+page"),
                    json!({"drafts":[revision("other", "v2")]}),
                ),
                (
                    "GET",
                    format!("{base}/phone?format=raw"),
                    json!({"id":"phone","message":{"id":"v1","raw":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&received)}}),
                ),
                ("POST", base.into(), revision("snail", "m1")),
                (
                    "GET",
                    format!("{base}/snail?format=minimal"),
                    revision("snail", "m1"),
                ),
                ("PUT", format!("{base}/snail"), revision("snail", "m2")),
                (
                    "GET",
                    format!("{base}/snail?format=minimal"),
                    revision("snail", "m2"),
                ),
                (
                    "GET",
                    format!("{base}/snail?format=minimal"),
                    revision("snail", "m2"),
                ),
                ("DELETE", format!("{base}/snail"), Value::Null),
            ];
            for (method, path, response) in list {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), format!("{method} {path} HTTP/1.1"));
                let mut length = 0;
                let mut auth = false;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    let header = line.to_ascii_lowercase();
                    auth |= header.trim() == "authorization: bearer fixture";
                    if let Some(value) = header.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                assert!(auth);
                if matches!(method, "POST" | "PUT") {
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let json: Value = serde_json::from_slice(&body).unwrap();
                    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(json["message"]["raw"].as_str().unwrap())
                        .unwrap();
                    assert!(data.ends_with(&received));
                    assert_eq!(
                        mime::draft_revision(&data).as_deref(),
                        Some(crate::cache::hash_bytes(&received).as_str())
                    );
                }
                if method == "DELETE" {
                    write!(
                        stream,
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                } else {
                    let body = response.to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            }
        });
        let mut client = GmailClient::new(Arc::new(FixedToken("fixture".into()))).unwrap();
        client.test_base = Some(origin);
        let remote = client.remote_drafts().unwrap();
        assert_eq!(
            remote
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["phone", "other"]
        );
        assert_eq!(client.remote_draft_raw(&remote[0]).unwrap(), mime);
        let posted = client.put_remote_draft(None, &mime).unwrap();
        let replaced = client.put_remote_draft(Some(&posted), &mime).unwrap();
        assert_eq!(posted.id, replaced.id);
        assert_ne!(posted.version, replaced.version);
        assert!(client.delete_remote_draft(&posted).is_err());
        client.delete_remote_draft(&replaced).unwrap();
        server.join().unwrap();
    }

    fn raw(subject: &str, message_id: &str) -> Vec<u8> {
        format!(
            "From: Ada <ada@example.com>\r\nTo: me@example.com\r\nSubject: {subject}\r\n\
             Message-ID: <{message_id}>\r\nDate: Mon, 21 Sep 2026 09:00:00 +0000\r\n\r\nhello\r\n"
        )
        .into_bytes()
    }

    /// Gmail for the historical download: numbered pages of ids, some gone by fetch time, and
    /// a switch to fail the next call.
    struct FakeHistory {
        pages: Vec<Vec<String>>,
        gone: Vec<String>,
        fail_next: std::sync::Mutex<Option<GmailError>>,
        lists: std::sync::atomic::AtomicUsize,
        fetched: std::sync::Mutex<Vec<String>>,
    }

    impl FakeHistory {
        fn new(pages: &[&[&str]]) -> Self {
            Self {
                pages: pages
                    .iter()
                    .map(|page| page.iter().map(|id| id.to_string()).collect())
                    .collect(),
                gone: Vec::new(),
                fail_next: std::sync::Mutex::new(None),
                lists: Default::default(),
                fetched: Default::default(),
            }
        }

        fn fail_with(&self, kind: ApiError, status: u16) {
            *self.fail_next.lock().unwrap() = Some(GmailError {
                kind,
                status,
                message: "boom".into(),
            });
        }

        fn check(&self) -> Result<()> {
            match self.fail_next.lock().unwrap().take() {
                Some(error) => Err(error.into()),
                None => Ok(()),
            }
        }
    }

    impl HistorySource for FakeHistory {
        fn head(&self) -> Result<Option<u64>> {
            Ok(Some(777))
        }

        fn list(&self, _query: &str, page_token: Option<&str>) -> Result<MessageList> {
            self.check()?;
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let index: usize = page_token.map_or(0, |token| token[1..].parse().unwrap());
            Ok(MessageList {
                ids: self.pages[index].clone(),
                next_page_token: (index + 1 < self.pages.len()).then(|| format!("p{}", index + 1)),
                estimate: Some(self.pages.iter().map(Vec::len).sum::<usize>() as u64),
            })
        }

        fn import(
            &self,
            store: &Store,
            account_id: i64,
            ids: &[String],
            progress: &mut dyn FnMut(usize, usize),
        ) -> Result<usize> {
            self.check()?;
            let mut inserted = 0;
            for (index, id) in ids.iter().enumerate() {
                if self.gone.contains(id) {
                    continue;
                }
                self.fetched.lock().unwrap().push(id.clone());
                let body = raw(&format!("message {id}"), &format!("{id}@x"));
                if import_message(store, account_id, None, id, &meta(id, &["INBOX"]), &body)? {
                    inserted += 1;
                }
                progress(index + 1, ids.len());
            }
            Ok(inserted)
        }
    }

    fn step(fake: &FakeHistory, store: &Store, account: i64, query: &str) -> HistoryStepReport {
        history_step_with(fake, store, account, query, 2, None, &mut |_, _| {}).unwrap()
    }

    #[test]
    fn history_pages_through_everything_and_completes() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let mut fake = FakeHistory::new(&[&["m5", "m4", "m3"], &["m2", "m1"]]);
        fake.gone = vec!["m2".into()];
        // Recent mail the live sync already has is skipped, not fetched.
        import_message(
            &store,
            account,
            None,
            "m4",
            &meta("m4", &["INBOX"]),
            &raw("m4", "m4@x"),
        )
        .unwrap();

        let mut reports = Vec::new();
        for _ in 0..10 {
            let report = step(&fake, &store, account, "-in:chats");
            reports.push(report.clone());
            if !report.more {
                break;
            }
        }
        assert_eq!(reports.last().unwrap().status, HistoryStatus::Complete);
        assert_eq!(fake.lists.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            *fake.fetched.lock().unwrap(),
            ["m5", "m3", "m1"],
            "newest first"
        );
        let state = store.history_backfill(account).unwrap().unwrap();
        assert_eq!(
            (
                state.discovered,
                state.processed,
                state.downloaded,
                state.skipped,
                state.vanished
            ),
            (5, 5, 3, 1, 1)
        );
        assert_eq!(state.head_history_id, Some(777));
        assert!(state.logical_bytes > 0 && state.physical_bytes > 0);
        assert!(state.completed_at.is_some());
        assert_eq!(
            store.get_sync_state(account, "gmail", "").unwrap(),
            None,
            "live untouched"
        );
        // Complete stays complete.
        assert_eq!(
            step(&fake, &store, account, "-in:chats").status,
            HistoryStatus::Complete
        );
    }

    #[test]
    fn history_survives_failures_restarts_and_query_changes() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let fake = FakeHistory::new(&[&["a3", "a2"], &["a1"]]);
        assert!(step(&fake, &store, account, "q1").more);

        // A throttled fetch keeps the slice and the cursor, and records the error.
        fake.fail_with(ApiError::Retryable, 429);
        let run = |fake: &FakeHistory| {
            history_step_with(fake, &store, account, "q1", 2, None, &mut |_, _| {})
        };
        assert!(run(&fake).is_err());
        let state = store.history_backfill(account).unwrap().unwrap();
        assert_eq!(state.status, HistoryStatus::Running);
        assert!(state.pending_ids.is_empty(), "the first page is used up");
        assert!(state.last_error.is_some());
        assert_eq!(
            state.next_page_token.as_deref(),
            Some("p1"),
            "the token is not lost"
        );

        // An expired page token lists again from the top; stored mail is skipped.
        fake.fail_with(ApiError::HistoryExpired, 404);
        assert!(run(&fake).is_err());
        assert!(!store.history_backfill(account).unwrap().unwrap().listed);
        while step(&fake, &store, account, "q1").more {}
        assert_eq!(
            *fake.fetched.lock().unwrap(),
            ["a3", "a2", "a1"],
            "nothing twice"
        );

        // Pause holds; resume continues.
        let fresh = FakeHistory::new(&[&["b2", "b1"], &["b0"]]);
        assert!(
            step(&fresh, &store, account, "q2").more,
            "a new query starts over"
        );
        store.set_history_paused(account, true, 1).unwrap();
        let paused = step(&fresh, &store, account, "q2");
        assert_eq!((paused.status, paused.more), (HistoryStatus::Paused, false));
        store.set_history_paused(account, false, 2).unwrap();
        while step(&fresh, &store, account, "q2").more {}
        assert_eq!(*fresh.fetched.lock().unwrap(), ["b2", "b1", "b0"]);

        // A refused query fails until Retry.
        let refused = FakeHistory::new(&[&["c1"]]);
        refused.fail_with(ApiError::Other, 400);
        assert!(
            history_step_with(&refused, &store, account, "q3", 2, None, &mut |_, _| {}).is_err()
        );
        assert_eq!(
            step(&refused, &store, account, "q3").status,
            HistoryStatus::Failed
        );
        store.set_history_paused(account, false, 3).unwrap();
        assert_eq!(
            step(&refused, &store, account, "q3").status,
            HistoryStatus::Complete
        );
    }

    #[test]
    fn history_pauses_on_low_disk_until_resumed() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let fake = FakeHistory::new(&[&["m1"]]);
        let gib = 1024 * 1024 * 1024;
        let low = crate::disk::DiskSpace {
            available: gib,
            total: 500 * gib,
        };
        let report =
            history_step_with(&fake, &store, account, "q", 2, Some(low), &mut |_, _| {}).unwrap();
        assert_eq!(report.status, HistoryStatus::Paused);
        let state = store.history_backfill(account).unwrap().unwrap();
        assert_eq!(state.pause_reason, Some(PauseReason::LowDisk));
        assert!(state.last_error.unwrap().contains("free"));
        assert!(fake.fetched.lock().unwrap().is_empty(), "nothing written");
        // Space freed is not enough on its own: the user resumes.
        assert_eq!(
            step(&fake, &store, account, "q").status,
            HistoryStatus::Paused
        );
        store.set_history_paused(account, false, 1).unwrap();
        assert_eq!(
            step(&fake, &store, account, "q").status,
            HistoryStatus::Complete
        );
    }

    fn meta(id: &str, labels: &[&str]) -> MessageMeta {
        MessageMeta {
            id: id.into(),
            thread_id: Some(format!("t-{id}")),
            label_ids: labels.iter().map(|label| label.to_string()).collect(),
        }
    }

    fn mailbox_of(store: &Store, message_id: i64) -> String {
        store
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT b.name FROM message m JOIN mailbox b ON b.id = m.mailbox_id WHERE m.id = ?1",
                    [message_id],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
    }

    #[test]
    fn calls_are_charged_what_gmail_charges() {
        assert_eq!(quota_cost("GET", &message_raw_url("m1")), 20.0);
        assert_eq!(quota_cost("GET", &history_url(5, None)), 2.0);
        assert_eq!(
            quota_cost("GET", &format!("{BASE}/messages?maxResults=500&q=x")),
            5.0
        );
        assert_eq!(quota_cost("POST", &modify_url("m1")), 5.0);
        assert_eq!(quota_cost("POST", &send_url()), 100.0);
        assert_eq!(
            quota_cost("GET", &format!("{BASE}/threads/t1?format=full")),
            40.0
        );
        assert_eq!(quota_cost("GET", &profile_url()), 1.0);
    }

    #[test]
    fn the_limiter_never_lets_a_minute_exceed_its_budget() {
        let limiter = QuotaLimiter::new(5_400.0);
        let start = std::time::Instant::now();
        // Simulate fetches as fast as the limiter admits them for one minute.
        let mut now = start;
        let mut spent = 0.0;
        while now < start + Duration::from_secs(60) {
            let wait = limiter.reserve(20.0, now);
            if wait.is_zero() {
                spent += 20.0;
            } else {
                now += wait;
            }
        }
        assert!(spent <= 6_000.0, "spent {spent} units in a minute");
        // And it does not starve: close to the configured rate.
        assert!(spent >= 5_400.0, "spent only {spent}");
    }

    #[test]
    fn a_throttle_pauses_everyone_then_restarts_from_empty() {
        let limiter = QuotaLimiter::new(6_000.0);
        let now = std::time::Instant::now();
        assert!(limiter.reserve(20.0, now).is_zero());
        limiter.pause(Duration::from_secs(5));
        let wait = limiter.reserve(20.0, now + Duration::from_secs(1));
        assert!(wait >= Duration::from_secs(3), "{wait:?}");
        // Just after the pause there is no burst left to spend.
        assert!(
            !limiter
                .reserve(20.0, now + Duration::from_secs(6))
                .is_zero()
        );
    }

    #[test]
    fn a_raw_response_carries_its_labels_and_thread() {
        let encoded = encode_raw(b"Subject: hi\r\n\r\nbody");
        let (meta, bytes) = parse_raw_message(&json!({
            "id": "m1", "threadId": "t1", "labelIds": ["INBOX", "UNREAD"], "raw": encoded
        }))
        .unwrap();
        assert_eq!(meta.thread_id.as_deref(), Some("t1"));
        assert_eq!(meta.label_ids, vec!["INBOX", "UNREAD"]);
        assert_eq!(bytes, b"Subject: hi\r\n\r\nbody");
        assert!(parse_raw_message(&json!({"id": "m1"})).is_err());
    }

    #[test]
    fn label_records_merge_without_duplicates() {
        let mut labels = vec!["INBOX".to_string(), "UNREAD".to_string()];
        merge_labels(
            &mut labels,
            &["STARRED".into(), "INBOX".into()],
            &["UNREAD".into()],
        );
        assert_eq!(labels, vec!["INBOX", "STARRED"]);
    }

    #[test]
    fn history_records_refile_delete_and_respect_pending_local_changes() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        assert!(
            import_message(
                &store,
                account,
                None,
                "m1",
                &meta("m1", &["INBOX", "UNREAD"]),
                &raw("One", "one@x")
            )
            .unwrap()
        );
        assert!(
            import_message(
                &store,
                account,
                None,
                "m2",
                &meta("m2", &["INBOX"]),
                &raw("Two", "two@x")
            )
            .unwrap()
        );
        assert!(
            import_message(
                &store,
                account,
                None,
                "m3",
                &meta("m3", &["INBOX"]),
                &raw("Three", "three@x")
            )
            .unwrap()
        );
        let (m1, _) = store.gmail_message_labels(account, "m1").unwrap().unwrap();
        let (m3, _) = store.gmail_message_labels(account, "m3").unwrap().unwrap();
        assert_eq!(mailbox_of(&store, m1), "Inbox");

        // The user archived m3 locally; that op has not reached Gmail yet.
        store
            .apply_triage(m3, &crate::triage::TriageAction::Archive, "archive:m3", 0)
            .unwrap();

        let client = GmailClient::new(Arc::new(FixedToken("unused".into()))).unwrap();
        let changes = Changes {
            deleted: vec!["m2".into()],
            labels: vec![
                // Archived and read elsewhere (the phone).
                LabelChange {
                    id: "m1".into(),
                    added: vec![],
                    removed: vec!["INBOX".into(), "UNREAD".into()],
                },
                // A stale "still in the inbox" view of m3 must not undo the local archive.
                LabelChange {
                    id: "m3".into(),
                    added: vec!["STARRED".into()],
                    removed: vec![],
                },
                // Outside the window: ignored, not an error.
                LabelChange {
                    id: "unknown".into(),
                    added: vec!["INBOX".into()],
                    removed: vec![],
                },
            ],
            ..Default::default()
        };
        let report = client
            .apply_changes(&store, account, &changes, &mut |_, _| {})
            .unwrap();
        assert_eq!(
            report,
            ApplyReport {
                inserted: 0,
                deleted: 1,
                relabelled: 1
            }
        );

        assert_eq!(mailbox_of(&store, m1), "Archive");
        assert!(!store.message(m1).unwrap().unwrap().unread);
        assert!(!store.gmail_message_exists(account, "m2").unwrap());
        assert_eq!(mailbox_of(&store, m3), "Archive");
        let (_, m3_labels) = store.gmail_message_labels(account, "m3").unwrap().unwrap();
        assert!(
            !m3_labels.contains(&"STARRED".to_string()),
            "skipped while the op is pending"
        );

        // Counters follow the moves: nothing left in the inbox.
        let inbox = store
            .mailboxes()
            .unwrap()
            .into_iter()
            .find(|b| b.name == "Inbox")
            .unwrap();
        assert_eq!((inbox.total, inbox.unread), (0, 0));
    }

    #[test]
    fn the_real_sent_copy_replaces_the_local_stand_in() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .insert_account("gmail", "me@example.com", None, 0)
            .unwrap();
        let sent = store.ensure_mailbox(account, "Sent", "sent").unwrap();
        store
            .insert_message(&NewMessage {
                account_id: account,
                mailbox_id: Some(sent),
                provider: Some(ProviderRef::Gmail {
                    id: "sent-abc".into(),
                    thread_id: None,
                    history_id: None,
                }),
                message_id: Some("mine@x".into()),
                ..Default::default()
            })
            .unwrap();
        import_message(
            &store,
            account,
            None,
            "real",
            &meta("real", &["SENT"]),
            &raw("Mine", "mine@x"),
        )
        .unwrap();
        let count: i64 = store
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM message WHERE mailbox_id = ?1",
                    [sent],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(count, 1);
        assert!(store.gmail_message_exists(account, "real").unwrap());
        assert!(!store.gmail_message_exists(account, "sent-abc").unwrap());
    }

    #[test]
    fn profile_takes_the_head_at_request_time() {
        let profile = parse_profile(&json!({
            "emailAddress": "me@x.com", "messagesTotal": 10, "threadsTotal": 5, "historyId": "999"
        }));
        assert_eq!(profile.email, "me@x.com");
        assert_eq!(profile.messages_total, 10);
        assert_eq!(profile.history_id, Some(999));
    }

    #[test]
    fn labels_distinguish_user_collections_from_system_folders() {
        let labels = parse_labels(&json!({
            "labels": [
                {"id": "INBOX", "name": "INBOX", "type": "system"},
                {"id": "Label_7", "name": "Receipts/2026", "type": "user"},
                {"id": "missing-name", "type": "user"}
            ]
        }));
        assert_eq!(
            labels,
            vec![
                GmailLabel {
                    id: "INBOX".into(),
                    name: "INBOX".into(),
                    user: false,
                },
                GmailLabel {
                    id: "Label_7".into(),
                    name: "Receipts/2026".into(),
                    user: true,
                },
            ]
        );
    }

    #[test]
    fn message_list_parses_ids_and_paging() {
        let list = parse_message_list(&json!({
            "messages": [{"id": "a"}, {"id": "b"}], "nextPageToken": "N", "resultSizeEstimate": 2
        }));
        assert_eq!(list.ids, vec!["a", "b"]);
        assert_eq!(list.next_page_token.as_deref(), Some("N"));
        assert!(parse_message_list(&json!({})).ids.is_empty());
    }

    #[test]
    fn raw_round_trips_and_tolerates_padding() {
        let raw = b"From: a@b.c\r\n\r\nhello\r\n";
        let encoded = encode_raw(raw);
        assert_eq!(decode_raw(&encoded).unwrap(), raw);
        // Gmail's raw is sometimes padded; the decoder must cope (E0.3).
        assert_eq!(decode_raw(&format!("{encoded}==")).unwrap(), raw);
    }

    #[test]
    fn the_backfill_window_is_the_last_thirty_days() {
        assert_eq!(backfill_query(30), "newer_than:30d");
    }

    #[test]
    fn gmail_labels_map_to_the_five_mailboxes() {
        let labels = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            mailbox_kind_for_labels(&labels(&["INBOX", "UNREAD"])),
            MailboxKind::Inbox
        );
        assert_eq!(
            mailbox_kind_for_labels(&labels(&["SENT"])),
            MailboxKind::Sent
        );
        assert_eq!(
            mailbox_kind_for_labels(&labels(&["DRAFT"])),
            MailboxKind::Drafts
        );
        assert_eq!(
            mailbox_kind_for_labels(&labels(&["TRASH"])),
            MailboxKind::Trash
        );
        // Archive is the absence of every system folder (E8.6).
        assert_eq!(
            mailbox_kind_for_labels(&labels(&["STARRED", "IMPORTANT"])),
            MailboxKind::Archive
        );
        assert_eq!(mailbox_kind_for_labels(&labels(&[])), MailboxKind::Archive);
        // Trash wins over a still-present INBOX.
        assert_eq!(
            mailbox_kind_for_labels(&labels(&["INBOX", "TRASH"])),
            MailboxKind::Trash
        );
    }

    #[test]
    fn message_meta_parses_thread_and_labels() {
        let meta = parse_message_meta(
            &json!({"id": "m1", "threadId": "t1", "labelIds": ["INBOX", "UNREAD"]}),
        );
        assert_eq!(meta.id, "m1");
        assert_eq!(meta.thread_id.as_deref(), Some("t1"));
        assert_eq!(meta.label_ids, vec!["INBOX", "UNREAD"]);
    }

    #[test]
    fn the_history_stream_is_never_filtered_by_label() {
        // E4.5: a filtered cursor goes stale, then expires.
        let url = history_url(1234, None);
        assert!(!url.contains("labelId"), "{url}");
        assert!(url.contains("startHistoryId=1234"));
        assert!(history_url(1, Some("TOKEN")).contains("pageToken=TOKEN"));
    }

    // E4.3: bodies come from `messages.get?format=raw`. `threads.get` has no raw format, so a
    // thread URL here would silently lose the original bytes.
    #[test]
    fn raw_fetches_are_per_message() {
        assert!(message_raw_url("m1").contains("/messages/m1?format=raw"));
    }

    #[test]
    fn the_user_agent_carries_the_literal_gzip() {
        assert!(USER_AGENT.contains("gzip"));
    }

    #[test]
    fn history_parses_every_record_type() {
        let page = parse_history(&json!({
            "history": [
                {"id": "100", "messages": [{"id": "m1"}]},
                {"id": "101", "messagesDeleted": [{"message": {"id": "m2"}}]},
                {"id": "105", "labelsAdded": [{"message": {"id": "m3"}, "labelIds": ["STARRED"]}]},
                {"id": "106", "labelsRemoved": [{"message": {"id": "m3"}, "labelIds": ["UNREAD"]}]}
            ],
            "historyId": "107",
            "nextPageToken": "NEXT"
        }));
        assert_eq!(page.records.len(), 4);
        assert_eq!(page.page_max_id, Some(106));
        assert_eq!(page.top_history_id, Some(107));
        assert_eq!(page.next_page_token.as_deref(), Some("NEXT"));
        assert!(matches!(&page.records[0].kind, RecordKind::Added(id) if id == "m1"));
        assert!(matches!(&page.records[1].kind, RecordKind::Deleted(id) if id == "m2"));
        assert!(
            matches!(&page.records[2].kind, RecordKind::LabelsAdded { labels, .. } if labels == &["STARRED"])
        );
    }

    #[test]
    fn the_cursor_prefers_the_last_record_processed() {
        // Processed pages up to history id 106; commit 106, not the top-level head 107.
        assert_eq!(committed_cursor(Some(106), Some(107)), Some(106));
        // No records at all: the top-level id is the only cursor.
        assert_eq!(committed_cursor(None, Some(107)), Some(107));
        assert_eq!(committed_cursor(Some(0), Some(107)), Some(107));
        assert_eq!(committed_cursor(None, None), None);
    }

    #[test]
    fn errors_classify_into_the_right_recovery() {
        assert_eq!(classify(404, "notFound", ""), ApiError::HistoryExpired);
        assert_eq!(
            classify(403, "rateLimitExceeded", "usageLimits"),
            ApiError::Retryable
        );
        assert_eq!(classify(429, "", ""), ApiError::Retryable);
        assert_eq!(classify(503, "", ""), ApiError::Retryable);
        assert_eq!(
            classify(403, "", "domainPolicy"),
            ApiError::WorkspaceBlocked
        );
        assert_eq!(classify(401, "", ""), ApiError::Auth);
        assert_eq!(classify(400, "badRequest", ""), ApiError::Other);
    }

    #[test]
    fn provider_backoff_is_exponential_jittered_and_capped() {
        let delays: Vec<_> = (1..=9)
            .map(|attempt| gmail_retry_delay(attempt, 429))
            .collect();
        assert!(delays[0] >= Duration::from_secs(2));
        assert!(delays.windows(2).all(|pair| pair[1] >= pair[0]));
        assert_eq!(*delays.last().unwrap(), Duration::from_secs(32));
    }

    #[test]
    fn adaptive_fetch_parallelism_halves_and_recovers_gradually() {
        let mut concurrency = AdaptiveConcurrency::default();
        assert_eq!(concurrency.current, 4);
        concurrency.throttled();
        assert_eq!(concurrency.current, 2);
        concurrency.clean_batch();
        concurrency.clean_batch();
        assert_eq!(concurrency.current, 2);
        concurrency.clean_batch();
        assert_eq!(concurrency.current, 3);
    }

    #[test]
    fn remote_headers_parse_and_ranges_use_epoch_seconds() {
        let json: Value = serde_json::json!({
            "id": "18c2",
            "internalDate": "1615900000123",
            "snippet": "Keys are with the concierge",
            "payload": {"headers": [
                {"name": "From", "value": "Landlord <l@example.com>"},
                {"name": "subject", "value": "Keys handover"}
            ]}
        });
        let header = parse_remote_header(&json);
        assert_eq!(header.id, "18c2");
        assert_eq!(header.subject.as_deref(), Some("Keys handover"));
        assert_eq!(header.from.as_deref(), Some("Landlord <l@example.com>"));
        assert_eq!(header.date, Some(1_615_900_000));
        assert_eq!(
            header.snippet.as_deref(),
            Some("Keys are with the concierge")
        );
        assert_eq!(range_query(100, 200), "after:100 before:200");
        assert!(message_headers_url("x").contains("format=metadata"));
    }
    #[test]
    fn remote_query_page_requests_only_ids_and_treats_query_and_cursor_as_data() {
        let url = search_page_url(
            r#"subject:"A & B" from:"a@example.test""#,
            Some("Label_72"),
            true,
            Some("a&other=value+#"),
            36,
        );
        let url = url::Url::parse(&url).unwrap();
        let kv = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(kv["q"], r#"subject:"A & B" from:"a@example.test""#);
        assert_eq!(
            kv["fields"],
            "messages(id),nextPageToken,resultSizeEstimate"
        );
        assert_eq!(kv["pageToken"], "a&other=value+#");
        assert_eq!(kv["includeSpamTrash"], "true");
        assert_eq!(kv["labelIds"], "Label_72");
        assert!(!valid_message_id("../profile"));
    }
}
