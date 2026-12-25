//! D2 account lifecycle over real IMAP and SMTP STARTTLS. Run scripts/imap-test/run-d2.sh.
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use snail_core::store::Store;
use snail_services::sync::SyncOptions;

/// Separate opt-in run using the same public cert for Dovecot and the local TLS SMTP sink.
#[test]
#[ignore = "run scripts/imap-test/run-d2.sh for the loopback TLS account fixture"]
fn d2_setup_and_reconnect_keep_the_same_mailbox_and_reject_wrong_credentials() {
    use std::sync::atomic::AtomicBool;

    use snail_services::auth::AccountStore;
    use snail_services::imap_account::{self, Preset, Settings};
    use snail_services::secrets::MemoryStore;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let address = format!("d2-bridge-{nonce}@example.test");
    let certificate = std::env::var_os("SNAIL_BRIDGE_TEST_CERT").expect("test certificate path");
    let smtp_port = std::env::var("SNAIL_BRIDGE_TEST_SMTP")
        .expect("test SMTP port")
        .parse()
        .unwrap();
    let imap_address = std::env::var("SNAIL_IMAP_TEST_ADDR").expect("test IMAP address");
    let imap_port = imap_address.rsplit_once(':').unwrap().1.parse().unwrap();
    let mut servers = Preset::Bridge.suggested(&address).unwrap();
    servers.imap.port = imap_port;
    servers.smtp.port = smtp_port;
    let settings = Settings {
        preset: Preset::Bridge,
        servers,
        bridge_certificate: Some(
            Settings::import_bridge_certificate(Path::new(&certificate)).unwrap(),
        ),
        microsoft_client_id: None,
        trusted: Vec::new(),
    };
    let store = Arc::new(Store::open_in_memory().unwrap());
    let accounts = Arc::new(AccountStore::new(
        store.clone(),
        Arc::new(MemoryStore::new()),
    ));
    let cancel = AtomicBool::new(false);

    let error = imap_account::connect(
        &accounts,
        &address,
        settings.clone(),
        "wrong",
        None,
        &cancel,
        1,
    )
    .err()
    .expect("setup must reject a wrong password");
    assert!(error.to_string().contains("refused"));
    assert!(store.accounts().unwrap().is_empty());

    let connected = imap_account::connect(
        &accounts,
        &address,
        settings.clone(),
        "test",
        None,
        &cancel,
        2,
    )
    .unwrap();
    assert!(!connected.existing);
    assert_eq!(address, connected.address);
    let (inbox_id, _) = store
        .mailbox_by_kind(connected.id, "inbox")
        .unwrap()
        .unwrap();
    assert!(
        store
            .mailbox_by_kind(connected.id, "sent")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .calendars_for_account(connected.id)
            .unwrap()
            .is_empty()
    );
    let saved = store.mail_account_settings(connected.id).unwrap().unwrap();
    assert!(!saved.contains("\"password\""));

    assert!(
        imap_account::connect(
            &accounts,
            &address,
            settings.clone(),
            "wrong",
            Some(connected.id),
            &cancel,
            3
        )
        .is_err()
    );
    let row = store.account_by_address("imap", &address).unwrap().unwrap();
    let mail = imap_account::open(store.clone(), accounts.clone(), &row).unwrap();
    mail.sync(&SyncOptions::default(), &mut |_, _| {}).unwrap();

    let reconnected = imap_account::connect(
        &accounts,
        &address,
        settings,
        "test",
        Some(connected.id),
        &cancel,
        4,
    )
    .unwrap();
    assert!(reconnected.existing);
    assert_eq!(reconnected.id, connected.id);
    assert_eq!(
        store
            .mailbox_by_kind(connected.id, "inbox")
            .unwrap()
            .unwrap()
            .0,
        inbox_id
    );
    assert_eq!(store.accounts().unwrap().len(), 1);
}
