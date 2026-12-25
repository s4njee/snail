//! Keeping Feeds and a feed service in step (backlog-rss R10.3, R10.4).
//!
//! A pass sends what changed here, then takes the service's subscriptions, articles and state.
//! Sending first means the lists that come back already include it; anything changed while the
//! pass runs is still queued, and its local state is left alone.

use anyhow::{Context as _, Result, ensure};

use snail_core::store::{EDIT_FOLDER, EDIT_TITLE, ServiceItem, ServiceOp, Store};

use crate::feed_service::{
    FeedService, Login, Refused, ServiceKind, Sink, normalize_base, sign_in,
};
use crate::feeds::{Connection, RefreshReport};
use crate::secrets::SecretStore;

/// The keychain entry with the service's password or API key.
pub(crate) const SECRET: &str = "feed-service";
/// How often Snail asks the service for news.
const SYNC_EVERY: i64 = 15 * 60;
/// How soon to carry on after a pass that left articles waiting.
const CATCH_UP: i64 = 30;

/// What Settings shows about the connected service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    pub kind: ServiceKind,
    pub address: String,
    pub username: String,
    pub last_sync_at: Option<i64>,
    pub error: Option<String>,
    /// Feeds read from the service, and feeds only Snail has.
    pub feeds: usize,
    pub local_feeds: usize,
    /// Changes not sent yet.
    pub waiting: usize,
}

/// What a pass changed here.
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    /// One per feed with new articles.
    pub feeds: Vec<RefreshReport>,
    pub error: Option<String>,
    /// Nothing was exchanged because this computer is offline.
    pub offline: bool,
}

pub fn status(store: &Store) -> Result<Option<ServiceStatus>> {
    let Some(service) = store.feed_service()? else {
        return Ok(None);
    };
    let feeds = store.feeds()?;
    let from_service = feeds.iter().filter(|feed| feed.from_service).count();
    let newsletters = feeds.iter().filter(|feed| feed.mail_list.is_some()).count();
    Ok(Some(ServiceStatus {
        kind: ServiceKind::parse(&service.kind).context("Snail doesn’t know this feed service")?,
        address: service.base_url,
        username: service.username,
        last_sync_at: service.last_sync_at,
        error: service.error,
        feeds: from_service,
        local_feeds: feeds.len() - from_service - newsletters,
        waiting: store.feed_service_ops()?.len(),
    }))
}

/// Sign in, remember the service and make the first pass. With `add_feeds`, feeds the service
/// lacks are added to it. Blocks.
pub fn connect(
    store: &Store,
    secrets: &dyn SecretStore,
    mut login: Login,
    add_feeds: bool,
    now: i64,
) -> Result<SyncReport> {
    ensure!(
        store.feed_service()?.is_none(),
        "Disconnect the feed service you have first."
    );
    login.username = login.username.trim().to_string();
    login.secret = login.secret.trim().to_string();
    ensure!(
        !login.username.is_empty() || login.kind == ServiceKind::Miniflux,
        "Enter your username."
    );
    ensure!(!login.secret.is_empty(), "Enter your password.");
    login.base_url = match login.kind.home() {
        Some(home) => home.into(),
        None => normalize_base(&login.base_url)?,
    };
    connect_at(store, secrets, login, add_feeds, now)
}

fn connect_at(
    store: &Store,
    secrets: &dyn SecretStore,
    login: Login,
    add_feeds: bool,
    now: i64,
) -> Result<SyncReport> {
    let (service, base_url) = sign_in(&login)?;
    secrets
        .set(SECRET, &login.secret)
        .context("Snail couldn’t save the password in your keychain")?;
    store.connect_feed_service(login.kind.key(), &base_url, &login.username, now)?;
    let connection = Connection::new(&crate::network::is_online);
    let mut report = pass(store, service.as_ref(), &connection, now);
    if add_feeds && report.error.is_none() {
        let local: Vec<i64> = store.feeds()?.iter().map(|feed| feed.id).collect();
        if store.queue_service_subscriptions(&local)? > 0 {
            let second = pass(store, service.as_ref(), &connection, now);
            report.feeds.extend(second.feeds);
            report.error = second.error;
        }
    }
    Ok(report)
}

/// Forget the service and its password. Its feeds stay in Snail.
pub fn disconnect(store: &Store, secrets: &dyn SecretStore) -> Result<()> {
    store.disconnect_feed_service()?;
    if let Err(error) = secrets.delete(SECRET) {
        log::warn!("feeds: could not remove the service's password: {error}");
    }
    Ok(())
}

/// Sync if a pass is due. `None` when it is not, or no service is connected. Blocks.
pub fn sync_due(
    store: &Store,
    secrets: &dyn SecretStore,
    connection: &Connection,
    now: i64,
) -> Option<SyncReport> {
    let service = store.feed_service().ok().flatten()?;
    if service.next_sync_at > now {
        return None;
    }
    Some(match open(store, secrets) {
        Ok(client) => pass(store, client.as_ref(), connection, now),
        Err(error) => failed(store, error, connection, now),
    })
}

/// Send what changed here, without asking for news. Blocks.
pub fn push(store: &Store, secrets: &dyn SecretStore) {
    match store.feed_service_ops() {
        Ok(ops) if !ops.is_empty() => {}
        _ => return,
    }
    let sent = open(store, secrets).and_then(|client| send(store, client.as_ref()));
    if let Err(error) = sent {
        // The next pass sends it, and shows the problem if there still is one.
        log::info!("feeds: could not send changes yet: {error:#}");
    }
}

fn open(store: &Store, secrets: &dyn SecretStore) -> Result<Box<dyn FeedService>> {
    let service = store
        .feed_service()?
        .context("No feed service is connected")?;
    let login = Login {
        kind: ServiceKind::parse(&service.kind).context("Snail doesn’t know this feed service")?,
        base_url: service.base_url,
        username: service.username,
        secret: secrets
            .get(SECRET)?
            .context("The password is missing from your keychain. Disconnect and connect again.")?,
    };
    Ok(sign_in(&login)?.0)
}

fn failed(store: &Store, error: anyhow::Error, connection: &Connection, now: i64) -> SyncReport {
    if connection.explains(&error) {
        // The sync stays due, so it runs as soon as there is a network again.
        return SyncReport {
            offline: true,
            ..Default::default()
        };
    }
    log::warn!("feeds: could not sync with the service: {error:#}");
    let message = error.to_string();
    if let Err(error) = store.record_feed_service_sync(now, now + SYNC_EVERY, None, Some(&message))
    {
        log::warn!("feeds: could not note a failed sync: {error}");
    }
    SyncReport {
        error: Some(message),
        ..Default::default()
    }
}

struct StoreSink<'a> {
    store: &'a Store,
    now: i64,
    fresh: std::collections::HashMap<i64, usize>,
}

impl Sink for StoreSink<'_> {
    fn unknown(&mut self, ids: &[String]) -> Result<Vec<String>> {
        self.store.unknown_service_items(ids)
    }

    fn store(&mut self, items: Vec<ServiceItem>) -> Result<()> {
        for (feed, count) in self.store.apply_service_items(&items, self.now)? {
            *self.fresh.entry(feed).or_default() += count;
        }
        Ok(())
    }

    fn missing(&mut self, ids: &[String]) -> Result<()> {
        self.store.skip_service_items(ids)
    }
}

fn pass(store: &Store, service: &dyn FeedService, connection: &Connection, now: i64) -> SyncReport {
    let mut sink = StoreSink {
        store,
        now,
        fresh: Default::default(),
    };
    let result = (|| {
        send(store, service)?;
        store.apply_service_feeds(&service.feeds()?, now)?;
        let cursor = store.feed_service()?.and_then(|service| service.cursor);
        let pulled = service.pull(cursor.as_deref(), now, &mut sink)?;
        if let Some(state) = &pulled.state {
            store.apply_service_state(&state.unread, &state.starred, now)?;
        }
        // Linking an article read here before may have queued that.
        send(store, service)?;
        let next = now + if pulled.more { CATCH_UP } else { SYNC_EVERY };
        store.record_feed_service_sync(now, next, pulled.cursor.as_deref(), None)
    })();
    let mut report = match result {
        Ok(()) => SyncReport::default(),
        Err(error) => failed(store, error, connection, now),
    };
    // Articles stored before a failure are here all the same.
    report.feeds = sink
        .fresh
        .into_iter()
        .map(|(feed_id, new_items)| RefreshReport {
            feed_id,
            new_items,
            ..Default::default()
        })
        .collect();
    report
}

/// Send every queued change. A change the service will never take is counted against it and
/// eventually dropped; anything else stops here, and the rest stays queued.
fn send(store: &Store, service: &dyn FeedService) -> Result<()> {
    let ops = store.feed_service_ops()?;
    let settle = |ids: &[i64], result: Result<()>| -> Result<()> {
        match result {
            Ok(()) => store.finish_feed_service_ops(ids),
            Err(error) => {
                let refused = error
                    .downcast_ref::<Refused>()
                    .is_some_and(Refused::is_final);
                if !refused {
                    return Err(error);
                }
                log::warn!("feeds: the service refused a change: {error:#}");
                let dropped = store.refuse_feed_service_ops(ids)?;
                if dropped > 0 {
                    log::warn!("feeds: gave up on {dropped} change(s)");
                }
                Ok(())
            }
        }
    };
    for op in ops
        .iter()
        .filter(|op| !matches!(op.kind.as_str(), "read" | "star"))
    {
        settle(&[op.id], send_feed_change(store, service, op))?;
    }
    for (kind, value) in [("read", 1), ("read", 0), ("star", 1), ("star", 0)] {
        let (ids, targets): (Vec<i64>, Vec<String>) = ops
            .iter()
            .filter(|op| op.kind == kind && op.value == value)
            .map(|op| (op.id, op.target.clone()))
            .unzip();
        if ids.is_empty() {
            continue;
        }
        let result = if kind == "read" {
            service.set_read(&targets, value == 1)
        } else {
            service.set_starred(&targets, value == 1)
        };
        settle(&ids, result)?;
    }
    Ok(())
}

fn send_feed_change(store: &Store, service: &dyn FeedService, op: &ServiceOp) -> Result<()> {
    if op.kind == "unsubscribe" {
        return match service.unsubscribe(&op.target) {
            // Unsubscribed elsewhere already.
            Err(error)
                if error
                    .downcast_ref::<Refused>()
                    .is_some_and(|refused| refused.status == 404) =>
            {
                Ok(())
            }
            result => result,
        };
    }
    let id: i64 = op.target.parse()?;
    let Some(feed) = store.service_feed_edit(id)? else {
        return Ok(());
    };
    let (remote, title, refile) = match feed.remote_id {
        Some(remote) => (
            remote,
            feed.title.filter(|_| op.value & EDIT_TITLE != 0),
            op.value & EDIT_FOLDER != 0,
        ),
        None => {
            let remote = service.subscribe(&feed.url)?;
            store.link_service_feed(id, &remote)?;
            // A name the user gave goes along; the feed's own name is the service's to know.
            (remote, feed.custom_title, feed.folder.is_some())
        }
    };
    if let Some(title) = &title {
        service.rename(&remote, title)?;
        store.record_service_feed_edit(id, Some(title), None)?;
    }
    if refile && feed.folder != feed.remote_folder {
        service.refile(
            &remote,
            feed.remote_folder.as_deref(),
            feed.folder.as_deref(),
        )?;
        store.record_service_feed_edit(id, None, Some(feed.folder.as_deref().unwrap_or("")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
