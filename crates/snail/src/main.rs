#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]
#![recursion_limit = "512"]

//! Snail's GPUI app: views, models, theme application, actions/keymap (plan.md §2).

use crate::crash::SpawnGuarded as _;
use crate::style::px;
use std::borrow::Cow;
use std::time::Instant;

use gpui_kit::component::Root;
use gpui_kit::*;

use snail_core::fixture::FixtureSpec;
use snail_core::paths::Paths;
use snail_core::providers::gmail::{FixedToken, GmailClient};
use snail_core::store::{NewMessage, OpenOptions, ProviderRef, Store};
use snail_services::auth::GoogleOAuth;
use std::sync::Arc;

mod account_form;
mod archive_cli;
mod background;
mod calendar_model;
mod calendar_view;
mod certificate;
mod commands;
mod compose;
mod compression_view;
mod compression_worker;
mod crash;
mod dev_overlay;
mod dock;
mod drag_out;
mod feeds_model;
mod feeds_view;
mod frame_stats;
mod html_view;
mod hygiene;
mod icons;
mod local_message;
mod mail_model;
mod mailboxes;
mod message_actions;
mod no_graphics;
mod notices;
mod notify;
mod onboarding;
#[cfg(test)]
mod open_bench;
mod pdf_message;
mod pgp_keys;
mod player;
mod preview;
mod quick_add;
mod reach;
mod reminder_model;
mod render_report;
mod rss;
mod settings;
mod settings_model;
mod settings_view;
mod shell;
mod smime_keys;
mod startup;
mod store_problem;
mod style;
mod sync_model;
mod system_open;
mod tracked;
mod updates;

fn main() {
    startup::begin();

    // A copy started to draw one page of a PDF reads and writes nothing else.
    let mut words = std::env::args_os().skip(1);
    if words.next().is_some_and(|word| word == preview::RENDER_PDF) {
        let page = words.next().unwrap_or_default();
        std::process::exit(i32::from(!preview::render_pdf_command(
            &page.to_string_lossy(),
        )));
    }

    // Identity and paths first, so every later log line lands in the file and nothing ever touches
    // the real mailbox when SNAIL_CONFIG_DIR / SNAIL_CACHE_DIR point at a fixture (plan.md E0.5).
    let paths = Paths::resolve();
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == store_problem::WIPE)
    {
        std::process::exit(store_problem::wipe(&paths));
    }
    let _ = paths.ensure();
    let _ = snail_core::paths::init_logging(&paths);
    crash::install(&paths);
    log::info!(
        "snail starting; config={:?} cache={:?}",
        paths.config,
        paths.cache
    );
    startup::mark("paths_and_logging");

    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let tool_mode = matches!(
        args.first().map(String::as_str),
        Some("archive" | "render-report")
    ) || args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--generate-fixture"
                | "--bench-store"
                | "--backfill-gmail"
                | "--import-eml"
                | "--drain-sends"
        )
    });
    store_problem::wait_if_relaunched();
    let desktop_args = system_open::arguments(std::env::args_os().skip(1));
    let primary = if tool_mode {
        None
    } else {
        match system_open::elect(&paths.config, &desktop_args) {
            Ok(system_open::Instance::Primary(primary)) => Some(primary),
            Ok(system_open::Instance::Forwarded) => return,
            Err(error) => {
                eprintln!("Could not start Snail’s desktop instance: {error:#}");
                return;
            }
        }
    };
    let theme_pref = settings::load(&paths);
    let settings_store = snail_core::settings::SettingsStore::new(&paths);
    settings::load_language(&settings_store);
    snail_core::proxy::apply(&settings_store.load("network"));

    // One store, opened before the window. Only the running app repairs a damaged one: a
    // command can run beside it (backlogv2 S3.1).
    let options = OpenOptions {
        repair: !tool_mode,
        without_backup: args.iter().any(|arg| arg == store_problem::WITHOUT_BACKUP),
    };
    let (store, repair) = match Store::open_with(&paths, options) {
        Ok((store, repair)) => (Arc::new(store), repair),
        Err(error) => {
            log::error!("could not open the store: {error}");
            if tool_mode {
                eprintln!("Could not open Snail’s database: {error}");
                std::process::exit(1);
            }
            gpui_kit::application()
                .with_assets(gpui_kit::assets::Assets)
                .run(move |cx| {
                    gpui_kit::init(cx);
                    cx.text_system()
                        .add_fonts(bundled_fonts())
                        .expect("the bundled fonts load");
                    settings::install(settings_store, theme_pref, cx);
                    store_problem::open(paths, &error, cx);
                    cx.activate(true);
                });
            return;
        }
    };
    // New stored mail is written at the chosen zstd level (backlog E20.5).
    let storage = settings::load_storage(&paths);
    let compression_level = storage.level();
    store.cache().set_level(compression_level);
    store.cache().set_pack_codec(storage.codec.pack_codec());
    // Pause, CPU use and on-battery for background compression (E26.4, E26.5).
    snail_core::activity::set_control(settings::load_compression(&paths).control());

    // Benchmark and fixture modes never open a window (E0.9, E2.9, E17.1).
    // `snail archive …` looks after the mail archive without a window (E23.10, E23.11).
    if args.first().map(String::as_str) == Some("archive") {
        if let Err(error) = archive_cli::run(&store, &args[1..]) {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    // `snail render-report` measures how much of the stored mail the HTML renderer shows as its
    // sender meant (backlogv2 S5.2).
    if args.first().map(String::as_str) == Some("render-report") {
        if let Err(error) = render_report::run(&store, &args[1..]) {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    if args.iter().any(|arg| {
        arg == "--generate-fixture"
            || arg == "--bench-store"
            || arg == "--backfill-gmail"
            || arg == "--import-eml"
            || arg == "--drain-sends"
    }) {
        if let Err(error) = run_store_cli(&paths, &args) {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    let fixture_mode = args.iter().any(|arg| arg == "--fixture");
    let mail_scroll_bench = args.iter().any(|arg| arg == "--bench-mail-scroll");
    let test_notification = args.iter().any(|arg| arg == "--test-notification");
    if fixture_mode {
        let store = Store::open(&paths).expect("open the fixture store");
        store.cache().set_level(compression_level);
        store.cache().set_pack_codec(storage.codec.pack_codec());
        let count: i64 = store
            .with_db(|conn| {
                Ok(conn.query_row("SELECT count(*) FROM message", [], |row| row.get(0))?)
            })
            .unwrap_or(0);
        if count == 0 {
            let spec = if mail_scroll_bench {
                FixtureSpec {
                    accounts: 1,
                    mailboxes: 1,
                    messages: 200_000,
                    events: 0,
                    ..FixtureSpec::default()
                }
            } else {
                FixtureSpec {
                    day: fixture_day(),
                    ..FixtureSpec::default()
                }
            };
            let report =
                snail_core::fixture::generate(&store, &spec).expect("generate the fixture");
            log::info!("generated fixture: {} messages", report.messages);
        }
    }

    // Without the asset source every gpui-kit icon, including the Windows/Linux window controls,
    // silently paints nothing (plan.md §1.2, E1.1).
    let native_open = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let forwarded_native = native_open.clone();
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    app.on_open_urls(move |urls| {
        forwarded_native
            .borrow_mut()
            .extend(urls.into_iter().take(24))
    });
    // A click on the Dock icon with every window closed.
    app.on_reopen(background::show);
    app.run(move |cx| {
        startup::mark("app_launched");
        // Windows toast attribution and taskbar grouping require a stable process identity.
        // Set it before GPUI initialization opens a window or any service posts a notification.
        cx.set_app_identity(
            if fixture_mode {
                "dev.snail.fixture"
            } else {
                snail_core::paths::APP_ID
            },
            if fixture_mode {
                "Snail Fixture"
            } else {
                "Snail"
            },
        );
        dock::set_app_id(if fixture_mode {
            "dev.snail.fixture"
        } else {
            snail_core::paths::APP_ID
        });
        gpui_kit::init(cx);
        startup::mark("gpui_init");

        // Fonts must be registered before the window opens or the first frame falls back to the
        // system face (plan.md E1.1). Self-hosted, bundled, no runtime fetch.
        cx.text_system()
            .add_fonts(bundled_fonts())
            .expect("the bundled Instrument Sans / Newsreader / DM Mono load");
        startup::mark("fonts");

        settings::install(settings_store.clone(), theme_pref, cx);
        commands::install(cx);
        reach::install(cx);
        startup::mark("component_theme");
        let mail = mail_model::MailModel::new(store.clone());
        let calendar = calendar_model::CalendarModel::new(store.clone()).with_mail(mail.clone());
        let feeds = feeds_model::FeedsModel::new(store.clone(), paths.cache.join("episodes"));
        let settings_model =
            settings_model::SettingsModel::new(store.clone(), paths.clone(), mail.clone());
        // Fixture and benchmark stores hold made-up accounts; never sync those (E0.5).
        let sync_enabled = !fixture_mode && std::env::var_os("SNAIL_NO_SYNC").is_none();
        if !fixture_mode
            && snail_services::system_search::supported()
            && std::env::var_os("SNAIL_NO_SYNC").is_none()
        {
            let index_store = store.clone();
            cx.spawn(async move |cx| {
                loop {
                    let store = index_store.clone();
                    let result = cx
                        .background_executor()
                        .spawn_guarded(
                            async move { snail_services::system_search::refresh(&store) },
                        )
                        .await;
                    if let Err(error) = result {
                        // The directory and file names may themselves contain mail metadata.
                        log::warn!(
                            "System search could not refresh ({})",
                            error
                                .downcast_ref::<std::io::Error>()
                                .map_or("index unavailable", |_| "file access")
                        );
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(120))
                        .await;
                }
            })
            .detach();
        }
        notices::Notices::install(
            paths.clone(),
            settings_model.clone(),
            repair,
            crash::take_unseen(&paths),
            cx,
        );
        let sync = sync_model::SyncHub::install(store.clone(), sync_enabled, cx);
        updates::UpdateHub::install(&paths, sync_enabled, cx);
        // Before anything posts: GPUI's own permission request leaves out badges.
        notify::request_permission();
        let _reminders = reminder_model::ReminderHub::install(store.clone(), cx);
        // A clicked new-mail notification opens its message (E16.8); the summary just
        // brings the app forward.
        let notification_store = store.clone();
        let notification_mail = mail.clone();
        cx.on_system_notification_response(move |response, cx| {
            if let Some(token) = notify::mail_alert_from_tag(&response.tag) {
                notify::respond_mail_alert(
                    notification_mail.clone(),
                    token.to_owned(),
                    response.action_id.as_deref(),
                    cx,
                );
                return;
            }
            if let Some(day) = notify::morning_summary_from_tag(&response.tag) {
                background::show(cx);
                if let Some(hub) = sync_model::SyncHub::global(cx) {
                    hub.update(cx, |hub, cx| hub.open_timeline_day(day, cx));
                }
                return;
            }
            if let Some(day) = notify::day_plan_from_tag(&response.tag) {
                background::show(cx);
                if let Some(hub) = sync_model::SyncHub::global(cx) {
                    hub.update(cx, |hub, cx| hub.open_day_plan(day, cx));
                }
                return;
            }
            if let Some(delivery) = notify::reminder_item_from_tag(&response.tag) {
                reminder_model::respond(
                    notification_store.clone(),
                    delivery,
                    response.action_id.as_deref(),
                    cx,
                );
                return;
            }
            if let Some((delivery, _)) = notify::event_alert_from_tag(&response.tag) {
                use snail_services::reminders::EventSnooze;
                let choice = match response.action_id.as_deref() {
                    Some(notify::EVENT_SNOOZE_5) => Some(EventSnooze::FiveMinutes),
                    Some(notify::EVENT_SNOOZE_10) => Some(EventSnooze::TenMinutes),
                    Some(notify::EVENT_SNOOZE_START) => Some(EventSnooze::UntilStart),
                    _ => None,
                };
                if let Some(choice) = choice {
                    reminder_model::snooze_event(
                        notification_store.clone(),
                        delivery,
                        choice,
                        response.tag.clone(),
                        cx,
                    );
                    return;
                }
            }
            // C2.6: "Join" on a calendar alert opens the meeting, not Snail.
            if response.action_id.as_deref() == Some(notify::JOIN_ACTION)
                && let Some((event_id, _)) = notify::reminder_from_tag(&response.tag)
                && let Some(link) = notification_store
                    .event_by_id(event_id)
                    .ok()
                    .flatten()
                    .and_then(|row| snail_core::meeting::for_event(&row.event))
            {
                cx.open_url(&link.url);
                return;
            }
            let feed_item = notify::feed_item_from_tag(&response.tag);
            if feed_item.is_some() || response.tag.as_ref() == notify::FEEDS_SUMMARY_TAG {
                let mark_read = response.action_id.as_deref() == Some(notify::MARK_READ_ACTION);
                if mark_read
                    && let Some(id) = feed_item
                    && background::mark_article_read(id, cx)
                {
                    return;
                }
                // Marking read from the notification leaves the app where it is.
                if !mark_read {
                    background::show(cx);
                }
                if let Some(hub) = sync_model::SyncHub::global(cx) {
                    hub.update(cx, |hub, cx| {
                        hub.answer_feed_notification(feed_item, mark_read, cx)
                    });
                }
                return;
            }
            background::show(cx);
            if let (Some(id), Some(hub)) = (
                notify::message_from_tag(&response.tag),
                sync_model::SyncHub::global(cx),
            ) {
                hub.update(cx, |hub, cx| hub.open_message(id, cx));
            } else if let (Some((event_id, occurrence_start)), Some(hub)) = (
                notify::reminder_from_tag(&response.tag),
                sync_model::SyncHub::global(cx),
            ) {
                hub.update(cx, |hub, cx| {
                    hub.open_calendar_event(event_id, occurrence_start, cx)
                });
            }
        });
        let external_mail = mail.clone();
        let (background_mail, background_feeds) = (mail.clone(), feeds.clone());
        // Again each time the window is opened after being closed.
        let open_main_window = move |cx: &mut App| -> AnyWindowHandle {
            let initial_width = if std::env::var_os("SNAIL_COMPACT_WINDOW").is_some() {
                760.
            } else {
                1240.
            };
            let bounds = Bounds::centered(None, size(px(initial_width), px(820.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(680.), px(600.))),
                    // Otherwise labwc and other compositors draw their own title bar over ours
                    // (plan.md §1.2, E1.2).
                    window_decorations: Some(WindowDecorations::Client),
                    // macOS draws the real traffic lights over a transparent 52px titlebar; the
                    // shell owns dragging (E1.2). Windows/Linux draw their own controls.
                    titlebar: Some(TitlebarOptions {
                        title: None,
                        appears_transparent: true,
                        traffic_light_position: Some(point(px(14.0), px(20.0))),
                        ..Default::default()
                    }),
                    app_owns_titlebar_drag: true,
                    // Wayland has no per-window icon: the compositor finds the desktop entry
                    // named after the app id (`scripts/install-linux.sh` installs
                    // `dev.snail.app.desktop`) and shows its icon.
                    app_id: Some(
                        if fixture_mode {
                            "dev.snail.fixture"
                        } else {
                            snail_core::paths::APP_ID
                        }
                        .into(),
                    ),
                    ..Default::default()
                },
                {
                    let (mail, calendar, feeds, settings_model, sync) = (
                        mail.clone(),
                        calendar.clone(),
                        feeds.clone(),
                        settings_model.clone(),
                        sync.clone(),
                    );
                    move |window, cx| {
                        startup::mark("window_opened");
                        dock::attach(window);
                        // On macOS a title would be painted over the shell's own bar.
                        if !cfg!(target_os = "macos") {
                            window.set_window_title("Snail");
                        }
                        // `Root` as the shell's parent so popovers, dialogs and context menus have
                        // somewhere to render (plan.md E1.1).
                        let shell = cx.new(|cx| {
                            shell::Shell::new(
                                mail,
                                calendar,
                                feeds,
                                settings_model,
                                sync,
                                window,
                                cx,
                            )
                        });
                        startup::mark("shell_built");
                        let root = cx.new(|cx| Root::new(shell, window, cx));
                        startup::mark("root_built");
                        // The first real frame, measured off the window rather than guessed.
                        window.on_next_frame(|_window, _cx| startup::mark("first_frame"));
                        root
                    }
                },
            )
            .unwrap_or_else(|error| no_graphics::end(&error))
            .into()
        };
        background::install(
            open_main_window,
            background_mail,
            background_feeds,
            args.iter().any(|arg| arg == background::HIDDEN),
            cx,
        );

        system_open::install(
            primary.expect("GUI instance"),
            native_open,
            desktop_args,
            external_mail,
            cx,
        );

        // `--test-notification`: post one sample notification, to check delivery and the
        // permission prompt from a bundle (`scripts/bundle.sh`) without waiting for mail.
        if test_notification {
            use notify::NotificationBackend as _;
            let notes = if fixture_mode && std::env::var_os("SNAIL_CONFIG_DIR").is_some() {
                // The ordinary test toast never grants actions on real mail. A disposable,
                // explicitly selected fixture can exercise the native buttons end to end.
                let through = store.notification_watermark().unwrap_or_default();
                let ranges = store
                    .accounts()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|row| snail_core::store::NotificationRange {
                        account: row.id,
                        after: 0,
                        through,
                    })
                    .collect::<Vec<_>>();
                let alerts = store
                    .collect_mail_alerts(
                        &ranges,
                        chrono::Utc::now().timestamp(),
                        2 * 86400,
                        3,
                        notify::MAX_INDIVIDUAL,
                    )
                    .unwrap_or_default();
                notify::new_mail(&alerts)
            } else {
                Vec::new()
            };
            if notes.is_empty() {
                cx.post_notification(notify::Note {
                    tag: "test".into(),
                    title: "Snail".into(),
                    body: "Notifications are working.".into(),
                    join: None,
                });
            } else {
                for note in notes {
                    cx.post_notification(note);
                }
            }
        }
    });
}

/// The fixture generator and store benchmarks, for `--generate-fixture` and `--bench-store`.
fn env_var(name: &str) -> anyhow::Result<String> {
    std::env::var(name).map_err(|_| anyhow::anyhow!("{name} is not set"))
}

/// Today, here: the day the fixture fills (backlog-calendar C8.5).
fn fixture_day() -> Option<(chrono::NaiveDate, chrono_tz::Tz)> {
    let zone = calendar_model::CalendarModel::local_timezone()
        .parse()
        .unwrap_or(chrono_tz::UTC);
    Some((chrono::Local::now().date_naive(), zone))
}

fn run_store_cli(paths: &Paths, args: &[String]) -> anyhow::Result<()> {
    let count = |flag: &str| -> Option<usize> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .and_then(|value| value.parse().ok())
    };

    if args.iter().any(|arg| arg == "--generate-fixture") {
        let spec = FixtureSpec {
            messages: count("--messages").unwrap_or(200_000),
            events: count("--events").unwrap_or(20_000),
            day: fixture_day(),
            ..FixtureSpec::default()
        };
        let store = Store::open(paths)?;
        let report = snail_core::fixture::generate(&store, &spec)?;
        println!(
            "fixture: {} accounts, {} mailboxes, {} messages, {} events, {} reminders in {} ms",
            report.accounts,
            report.mailboxes,
            report.messages,
            report.events,
            report.reminders,
            report.elapsed_ms
        );
    }

    if args.iter().any(|arg| arg == "--backfill-gmail") {
        // A dev command: reads the OAuth client and refresh token from the environment so nothing
        // secret is ever an argument or a committed file. Proves E4.2/E4.3/E4.22 end to end.
        let client_id = env_var("SNAIL_GOOGLE_CLIENT_ID")?;
        let client_secret = env_var("SNAIL_GOOGLE_CLIENT_SECRET")?;
        let refresh_token = env_var("SNAIL_GOOGLE_REFRESH_TOKEN")?;
        let oauth = GoogleOAuth::new(client_id, client_secret);
        let tokens = oauth.refresh(&refresh_token)?;

        let client = GmailClient::new(Arc::new(FixedToken(tokens.access_token)))?;
        let profile = client.profile()?;
        println!(
            "authenticated as {} ({} messages)",
            profile.email, profile.messages_total
        );

        let store = Store::open(paths)?;
        let account_id = match store.account_by_address("gmail", &profile.email)? {
            Some(account) => account.id,
            None => store.insert_account("gmail", &profile.email, None, 0)?,
        };
        let limit = count("--limit").unwrap_or(200);
        let report = client.backfill(&store, account_id, None, 30, limit)?;
        println!(
            "backfill: enumerated {}, inserted {}, head {:?}",
            report.enumerated, report.inserted, report.head_history_id
        );
    }

    if args.iter().any(|arg| arg == "--import-eml") {
        let path = args
            .iter()
            .position(|arg| arg == "--import-eml")
            .and_then(|index| args.get(index + 1))
            .ok_or_else(|| anyhow::anyhow!("--import-eml needs a path"))?;
        let bytes = std::fs::read(path)?;
        let parsed = snail_core::mime::parse_raw(&bytes)?;
        let store = Store::open(paths)?;
        let account_id = match store.account_by_address("local", "import@local")? {
            Some(account) => account.id,
            None => store.insert_account("local", "import@local", Some("Imported"), 0)?,
        };
        let mailbox = store.ensure_mailbox(account_id, "Inbox", "inbox")?;
        let thread = store.ensure_thread(account_id, None, parsed.subject.as_deref())?;
        let raw_hash = store.cache().put(&bytes)?;
        let inserted = store.insert_message_if_new(&NewMessage {
            account_id,
            mailbox_id: Some(mailbox),
            thread_id: Some(thread),
            provider: Some(ProviderRef::Gmail {
                id: format!("import-{raw_hash}"),
                thread_id: None,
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
            unread: true,
            has_attachments: !parsed.attachments.is_empty(),
            body_text: parsed
                .plain
                .map(|plain| snail_core::mime::search_text(&plain)),
            raw_hash: Some(raw_hash),
            ..Default::default()
        })?;
        store.recount_mailbox(mailbox)?;
        println!("imported {path}: inserted={inserted}");
    }

    if args.iter().any(|arg| arg == "--drain-sends") {
        let client_id = env_var("SNAIL_GOOGLE_CLIENT_ID")?;
        let client_secret = env_var("SNAIL_GOOGLE_CLIENT_SECRET")?;
        let refresh_token = env_var("SNAIL_GOOGLE_REFRESH_TOKEN")?;
        let oauth = GoogleOAuth::new(client_id, client_secret);
        let tokens = oauth.refresh(&refresh_token)?;
        let client = GmailClient::new(Arc::new(FixedToken(tokens.access_token)))?;
        let store = Store::open(paths)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        let report = snail_services::outbox::drain_sends(&store, &client, 20, now)?;
        println!(
            "send drain: {} sent, {} failed, {} dead",
            report.sent, report.failed, report.dead
        );
    }

    if args.iter().any(|arg| arg == "--bench-store") {
        let started = Instant::now();
        let store = Store::open(paths)?;
        let cold_open_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut report = snail_core::fixture::benchmark(&store)?;
        report.cold_open_ms = cold_open_ms;
        println!("store bench ({} messages):", report.messages);
        println!("  cold open        {:>8.1} ms", report.cold_open_ms);
        println!(
            "  mailbox page     {:>8.2} / {:>8.2} ms  (p50 / p99)",
            report.page_p50_ms, report.page_p99_ms
        );
        println!("  thread assemble  {:>8.2} ms", report.thread_assemble_ms);
        println!("  unread counts    {:>8.2} ms", report.unread_counts_ms);
        println!("  search (E9.3)    {:>8.2} ms", report.search_ms);
    }
    Ok(())
}

/// The bundled faces (plan.md §1.3): Instrument Sans (UI), Newsreader (message and event bodies),
/// DM Mono (times, dates, counts, labels), IBM Plex Sans/Mono for the Blackbird theme, and the
/// xcalibur suite's cuts of Inter and OpenMono for the Xcalibur theme (E27).
/// Self-hosted under the OFL; see `assets/fonts/LICENSES.md`.
fn bundled_fonts() -> Vec<Cow<'static, [u8]>> {
    vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/InstrumentSans-400.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/InstrumentSans-500.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/InstrumentSans-600.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/InstrumentSans-700.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Newsreader-400.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Newsreader-500.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/DMMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/DMMono-Medium.ttf")),
        // The Blackbird theme's interface faces (E22.4).
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexMono-Medium.ttf")),
        // The Xcalibur theme's faces (E27), the same files xxplorer bundles.
        Cow::Borrowed(include_bytes!("../assets/fonts/XcaliburInter-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/XcaliburInter-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/XcaliburInter-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!(
            "../assets/fonts/XcaliburOpenMono-Regular.ttf"
        )),
    ]
}
