//! Backlog S9.1: from choosing an uncached HTML message to having its body laid out.
//!
//! ```sh
//! cargo test --release -p snail --bin snail open_bench -- --ignored --nocapture
//! ```
//!
//! Runs the reading pane's own steps against a stored message: SQLite, the object cache, MIME,
//! sanitizing, the box tree, and layout with the window's real fonts. Painting the result is one
//! more frame, which the F2 overlay times. It needs a display (Xvfb is enough) and opens a
//! window, which macOS allows only on the main thread, so it does not run there.

#![cfg(not(target_os = "macos"))]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Not `*`: it would bring in GPUI's own `#[test]`.
use gpui_kit::{AppContext as _, Empty, WindowOptions};
use snail_core::mime::{Body, BodyPreference};
use snail_core::paths::Paths;
use snail_core::store::{NewMessage, ProviderRef, Store};

use crate::html_view::{Images, layout_document, prepare_document};
use crate::mail_model::MailModel;

/// The Linux budget for a click on an uncached HTML message (plan.md §4).
const BUDGET: Duration = Duration::from_millis(100);
const WIDTH: f32 = 640.0;
const RUNS: usize = 30;

/// A newsletter of `stories` table rows, each with a heading, an image box and a paragraph.
fn newsletter(stories: usize) -> String {
    let mut html = String::from(
        "<html><head><style>.card{padding:12px;border:1px solid #ddd}\
         h2{font-family:Georgia,serif;font-size:20px}p{font-size:15px;line-height:1.5}\
         @media screen and (min-width:600px){.card{width:580px!important}}</style></head><body>",
    );
    for story in 0..stories {
        html.push_str(&format!(
            "<table class=\"card\" width=\"100%\"><tr><td width=\"120\">\
             <img src=\"https://img.example.com/{story}.png\" width=\"120\" height=\"80\"></td>\
             <td><h2><a href=\"https://news.example.com/{story}\">Story number {story}</a></h2>\
             <p>{}</p></td></tr></table>",
            "The council met on Tuesday to discuss the plan, and <b>nobody</b> agreed. ".repeat(8)
        ));
    }
    html.push_str("</body></html>");
    html
}

fn percentile(times: &mut [Duration], share: f64) -> f64 {
    times.sort();
    times[((times.len() - 1) as f64 * share).round() as usize].as_secs_f64() * 1000.0
}

#[test]
#[ignore = "a benchmark that needs a display: run with --ignored --release"]
fn uncached_html_opens_within_budget() {
    let mut messages: Vec<(String, String)> = std::fs::read_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/e6-regressions"),
    )
    .unwrap()
    .map(|entry| {
        let path = entry.unwrap().path();
        (
            path.file_stem().unwrap().to_string_lossy().into_owned(),
            std::fs::read_to_string(&path).unwrap(),
        )
    })
    .collect();
    messages.sort();
    messages.push(("newsletter, 10 stories".into(), newsletter(10)));
    messages.push(("newsletter, 60 stories".into(), newsletter(60)));

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        Store::open(&Paths {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
            log: dir.path().join("log"),
        })
        .unwrap(),
    );
    let account = store
        .insert_account("imap", "me@example.com", None, 0)
        .unwrap();
    let mailbox = store.ensure_mailbox(account, "Inbox", "inbox").unwrap();
    for (index, (name, html)) in messages.iter().enumerate() {
        let raw = format!(
            "From: Sender <sender@example.com>\r\nTo: me@example.com\r\nSubject: {name}\r\n\
             MIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}"
        );
        store
            .insert_message_if_new(&NewMessage {
                account_id: account,
                mailbox_id: Some(mailbox),
                provider: Some(ProviderRef::Imap {
                    uid: index as u32 + 1,
                    uidvalidity: 1,
                    modseq: None,
                }),
                subject: Some(name.clone()),
                from_addr: Some("sender@example.com".into()),
                date: Some(1_790_000_000 - index as i64),
                raw_hash: Some(store.cache().put(raw.as_bytes()).unwrap()),
                ..Default::default()
            })
            .unwrap();
    }
    let ids: Vec<i64> = store
        .page(mailbox, 100, 0)
        .unwrap()
        .iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(ids.len(), messages.len());

    let slowest = std::rc::Rc::new(std::cell::Cell::new(0.0f64));
    let result = slowest.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.text_system().add_fonts(crate::bundled_fonts()).unwrap();
            let model = MailModel::new(store);
            cx.open_window(WindowOptions::default(), |window, cx| {
                for (id, (name, _)) in ids.iter().zip(&messages) {
                    let (mut read, mut layout, mut total) = (Vec::new(), Vec::new(), Vec::new());
                    for _ in 0..RUNS {
                        let started = Instant::now();
                        let source = model.reading_source(*id, BodyPreference::Html).unwrap();
                        let Body::Html(html) = &source.parsed.body else {
                            panic!("{name} has no HTML body");
                        };
                        let document = prepare_document(html);
                        let opened = started.elapsed();
                        let view = layout_document(
                            &document,
                            WIDTH,
                            window,
                            &Images::default(),
                            None,
                            true,
                            cx,
                        )
                        .unwrap_or_else(|error| panic!("{name}: {error:?}"));
                        let done = started.elapsed();
                        assert!(!view.fragments().is_empty());
                        read.push(opened);
                        layout.push(done - opened);
                        total.push(done);
                    }
                    // The first run also finds and shapes with fonts nothing has used yet.
                    let first = total[0].as_secs_f64() * 1000.0;
                    let p99 = percentile(&mut total, 0.99);
                    println!(
                        "{name:<24} first {first:>6.1} ms  p50 {:>6.1} ms  p99 {p99:>6.1} ms  \
                         (read and sanitize {:.1}, lay out {:.1})",
                        percentile(&mut total, 0.5),
                        percentile(&mut read, 0.5),
                        percentile(&mut layout, 0.5),
                    );
                    result.set(result.get().max(p99));
                }
                // Quitting before the event loop starts is ignored, so ask from inside it.
                cx.spawn(async move |cx| cx.update(|cx| cx.quit())).detach();
                cx.new(|_| Empty)
            })
            .unwrap();
        });
    assert!(
        slowest.get() < BUDGET.as_secs_f64() * 1000.0,
        "a message took {:.1} ms",
        slowest.get()
    );
}
