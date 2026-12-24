//! `snail archive …` (backlog E23.10, E23.11): look after the mail archive from a terminal, without
//! opening a window. `snail-cli` forwards these on Windows.
//!
//! ```text
//! snail archive status
//! snail archive pack
//! snail archive verify [--repair]
//! snail archive export --mbox <file> | --eml <dir>
//!                      [--account <address>] [--mailbox <name>] [--since <date>] [--until <date>]
//! snail archive bench [--sample <MB> | --all] [--opens <count>] [--dir <dir>] [--json <file>]
//! ```

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use snail_core::archive::bench;
use snail_core::store::{ArchiveWork, DamagedMessage, ExportFilter, Store};
use snail_services::auth::AccountStore;
use snail_services::secrets::KeyringStore;
use snail_services::sync::{GmailAccount, GoogleTokens, RepairReport};

const USAGE: &str = "usage: snail archive status | pack | verify [--repair] | \
                     export (--mbox <file> | --eml <dir>) [--account <address>] \
                     [--mailbox <name>] [--since YYYY-MM-DD] [--until YYYY-MM-DD] | \
                     bench [--sample <MB> | --all] [--opens <count>] [--dir <dir>] \
                     [--json <file>]";
/// Mail `bench` measures unless told otherwise, in MB.
const BENCH_SAMPLE_MB: u64 = 256;

pub fn run(store: &Arc<Store>, args: &[String]) -> Result<()> {
    let value = |flag: &str| -> Option<&str> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    };
    if args.iter().any(|arg| arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    match args.first().map(String::as_str) {
        Some("status") => status(store),
        Some("pack") => pack(store),
        Some("verify") => verify(store, args.iter().any(|arg| arg == "--repair")),
        Some("export") => {
            let filter = ExportFilter {
                account_id: value("--account")
                    .map(|address| account_id(store, address))
                    .transpose()?,
                mailbox_id: value("--mailbox")
                    .map(|name| mailbox_id(store, name))
                    .transpose()?,
                since: value("--since").map(day_start).transpose()?,
                until: value("--until").map(day_start).transpose()?,
            };
            let report = match (value("--mbox"), value("--eml")) {
                (Some(file), None) => store.export_mbox(&filter, &PathBuf::from(file))?,
                (None, Some(dir)) => store.export_eml(&filter, &PathBuf::from(dir))?,
                _ => bail!("{USAGE}"),
            };
            println!(
                "exported {} messages ({}); {} not stored locally",
                report.messages,
                megabytes(report.bytes),
                report.missing
            );
            Ok(())
        }
        Some("bench") => {
            let sample_mb = match value("--sample") {
                Some(megabytes) => megabytes.parse().context("--sample needs a number of MB")?,
                None => BENCH_SAMPLE_MB,
            };
            let options = bench::Options {
                sample_bytes: (!args.iter().any(|arg| arg == "--all"))
                    .then_some(sample_mb * 1_000_000),
                opens: match value("--opens") {
                    Some(count) => count.parse().context("--opens needs a number")?,
                    None => 500,
                },
                dir: value("--dir").map_or_else(std::env::temp_dir, PathBuf::from),
            };
            benchmark(store, &options, value("--json"))
        }
        _ => bail!("{USAGE}"),
    }
}

/// Compare codecs and pack layouts on the stored mail (E25.1). The table goes to stdout and the
/// progress to stderr, so the table can be redirected on its own.
fn benchmark(store: &Store, options: &bench::Options, json: Option<&str>) -> Result<()> {
    if !same_filesystem(&options.dir, store.cache().root()) {
        eprintln!(
            "note: {} is not on the filesystem that holds your mail, so disk use and cold opens \
             may differ; --dir chooses another place",
            options.dir.display()
        );
    }
    let report = bench::run(store, options, &mut |step| eprintln!("{step}"))?;
    if report.skipped > 0 {
        eprintln!(
            "{} messages had no readable copy on this computer",
            report.skipped
        );
    }
    if let Some(path) = json {
        std::fs::write(path, serde_json::to_string_pretty(&report)?)
            .with_context(|| format!("write {path}"))?;
    }
    print!("{}", report.markdown());
    Ok(())
}

fn same_filesystem(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let device = |path: &Path| std::fs::metadata(path).map(|metadata| metadata.dev()).ok();
        device(left) == device(right)
    }
    #[cfg(not(unix))]
    {
        let _ = (left, right);
        true
    }
}

fn status(store: &Store) -> Result<()> {
    let status = store.archive_status(now())?;
    println!(
        "{} packs, {} messages: {} of mail in {}",
        status.packs,
        status.packed_messages,
        megabytes(status.packed_logical),
        megabytes(status.packed_physical)
    );
    println!(
        "{} account-months waiting to be packed",
        status.months_waiting
    );
    if status.deleted_in_packs > 0 {
        println!(
            "{} deleted messages still in packs",
            status.deleted_in_packs
        );
    }
    if let Some(target) = status.recompress_to {
        println!(
            "recompressing to {}: {} packs left{}",
            target.label(),
            status.packs_to_recompress,
            if status.recompress_paused {
                " (paused)"
            } else {
                ""
            }
        );
    }
    for account in store.accounts()? {
        for year in store.storage_by_year(account.id)? {
            println!(
                "{} {}: {} messages, {} → {} on disk ({} loose, {} packed)",
                account.address,
                year.year,
                year.messages,
                megabytes(year.logical),
                megabytes(year.loose_disk + year.packed_disk),
                year.loose_messages,
                year.packed_messages
            );
        }
    }
    Ok(())
}

/// Pack and compact everything that is ready now, ignoring battery: the user asked.
fn pack(store: &Store) -> Result<()> {
    store.recover_archive()?;
    let codec = store.cache().pack_codec();
    let mut steps = 0;
    loop {
        let work = match store.pack_step(codec, now())? {
            ArchiveWork::Idle => store.compact_step(codec, now())?,
            work => work,
        };
        if work == ArchiveWork::Idle {
            break;
        }
        println!("{work:?}");
        steps += 1;
    }
    println!("{steps} steps; nothing more is ready");
    Ok(())
}

fn verify(store: &Arc<Store>, repair: bool) -> Result<()> {
    let terminal = std::io::stderr().is_terminal();
    let report = store.verify_archive(now(), &mut |done, total| {
        if terminal {
            eprint!("\rverifying {done}/{total}");
        }
    })?;
    if terminal {
        eprintln!();
    }
    println!(
        "{} packs ({} messages) and {} loose objects checked; {} damaged",
        report.packs,
        report.packed_messages,
        report.loose_objects,
        report.damaged.len()
    );
    let mut damaged = report.damaged;
    if repair && !damaged.is_empty() {
        let accounts = Arc::new(AccountStore::new(
            store.clone(),
            Arc::new(KeyringStore::new()),
        ));
        let repaired = repair_damaged(store, &accounts, &damaged)?;
        println!(
            "repaired {} from the provider, rewrote {} packs",
            repaired.repaired, repaired.repacked
        );
        damaged = repaired.unrepaired;
    }
    for message in &damaged {
        println!("  {}", describe(message));
    }
    if !damaged.is_empty() {
        bail!("{} messages are damaged", damaged.len());
    }
    Ok(())
}

/// Fetch damaged messages again, account by account (E23.10): Gmail by message id, iCloud by
/// folder and UID. Messages of other kinds of account are listed as unrepaired.
pub fn repair_damaged(
    store: &Arc<Store>,
    accounts: &Arc<AccountStore>,
    damaged: &[DamagedMessage],
) -> Result<RepairReport> {
    let mut total = RepairReport::default();
    let mut handled = std::collections::HashSet::new();
    for row in store.accounts()? {
        if !damaged.iter().any(|m| m.account_id == Some(row.id)) {
            continue;
        }
        let report = match row.kind.as_str() {
            "gmail" => {
                let oauth = accounts
                    .google_client()?
                    .ok_or_else(|| anyhow!("no Google client is configured"))?;
                let account = GmailAccount::new(
                    &row,
                    GoogleTokens::new(oauth, accounts.clone(), &row.address),
                )?;
                account.repair_damaged(store, damaged, now())
            }
            "icloud" => {
                let password = accounts
                    .icloud_app_password(&row.address)?
                    .ok_or_else(|| anyhow!("{} has no app-specific password saved", row.address))?;
                let mail =
                    crate::sync_model::connect_icloud_mail(store, accounts, &row, &password)?;
                mail.repair_damaged(damaged, now())
            }
            "imap" | "microsoft" => {
                snail_services::imap_account::open(store.clone(), accounts.clone(), &row)?
                    .repair_damaged(damaged, now())
            }
            _ => continue,
        }
        .map_err(|error| anyhow!("{}: {error}", row.address))?;
        total.repaired += report.repaired;
        total.repacked += report.repacked;
        total.unrepaired.extend(report.unrepaired);
        handled.insert(row.id);
    }
    total.unrepaired.extend(
        damaged
            .iter()
            .filter(|message| !message.account_id.is_some_and(|id| handled.contains(&id)))
            .cloned(),
    );
    Ok(total)
}

/// "2019-03-04 “Your order” (pack 3/2019-03-1.snailpack)".
pub fn describe(message: &DamagedMessage) -> String {
    let date = message
        .date
        .and_then(|date| chrono::DateTime::from_timestamp(date, 0))
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "undated".into());
    let subject = message.subject.as_deref().unwrap_or("(no subject)");
    let place = match &message.pack {
        Some(pack) => format!("pack {pack}"),
        None => "loose".into(),
    };
    format!(
        "{date} “{subject}” ({place}, {})",
        &message.hash[..12.min(message.hash.len())]
    )
}

pub(crate) fn account_id(store: &Store, address: &str) -> Result<i64> {
    store
        .accounts()?
        .into_iter()
        .find(|account| account.address.eq_ignore_ascii_case(address))
        .map(|account| account.id)
        .ok_or_else(|| anyhow!("no account {address}"))
}

fn mailbox_id(store: &Store, name: &str) -> Result<i64> {
    let matches: Vec<_> = store
        .mailboxes()?
        .into_iter()
        .filter(|mailbox| mailbox.name.eq_ignore_ascii_case(name))
        .collect();
    match matches.as_slice() {
        [mailbox] => Ok(mailbox.id),
        [] => bail!("no mailbox {name}"),
        _ => bail!("{name} names a mailbox in several accounts; add --account"),
    }
}

/// Midnight UTC at the start of `YYYY-MM-DD`.
pub(crate) fn day_start(text: &str) -> Result<i64> {
    let day = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .with_context(|| format!("{text} is not a YYYY-MM-DD date"))?;
    Ok(day
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc()
        .timestamp())
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{day_start, describe};
    use snail_core::store::DamagedMessage;

    #[test]
    fn dates_and_damage_read_plainly() {
        assert_eq!(day_start("2019-03-04").unwrap(), 1_551_657_600);
        assert!(day_start("March").is_err());
        let message = DamagedMessage {
            hash: "ab".repeat(32),
            pack: Some("3/2019-03-1.snailpack".into()),
            account_id: Some(3),
            gmail_id: Some("18c".into()),
            subject: Some("Your order".into()),
            date: Some(1_551_657_600),
        };
        assert_eq!(
            describe(&message),
            "2019-03-04 “Your order” (pack 3/2019-03-1.snailpack, abababababab)"
        );
    }
}
