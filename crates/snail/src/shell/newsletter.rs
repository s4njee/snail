//! The newsletter banner in Mail's reading pane (backlog-rss R9; backlog-prod D5.1): read a
//! newsletter in Feeds, follow its site's feed instead, or unsubscribe.

use crate::crash::SpawnGuarded as _;
use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_ui::words::tr;
use snail_ui::{tr, trn};

use snail_ui::text::TextRole;

use super::{Shell, WorkspaceMode};
use crate::feeds_model::{Candidate, Newsletter};
use crate::style;

/// The open message's newsletter, and where the banner's conversation stands.
pub(super) struct NewsletterBanner {
    message_id: i64,
    letter: Newsletter,
    stage: Stage,
}

#[derive(Clone)]
enum Stage {
    Idle,
    /// Looking for a feed on the newsletter's site before reading it in Feeds (R9.3).
    Looking,
    /// The site has a feed: follow it, or read the email anyway.
    SiteFeed(Candidate),
    /// "Unsubscribe" was pressed: say how, and wait for a second press.
    ConfirmUnsubscribe,
    Working(&'static str),
    Done(String),
}

/// How Snail would leave a list, from its `List-Unsubscribe` targets (D5.1).
enum Leave {
    /// RFC 8058: a POST Snail sends itself.
    OneClick(String),
    /// An email to the list, opened in Compose for the user to send.
    Mail(String),
    /// The sender's web page, opened in the browser.
    Web(String),
}

fn leave_by(letter: &Newsletter) -> Option<Leave> {
    let https = letter
        .unsubscribe
        .iter()
        .find(|target| target.to_ascii_lowercase().starts_with("https://"));
    let mailto = letter
        .unsubscribe
        .iter()
        .find(|target| target.to_ascii_lowercase().starts_with("mailto:"));
    match (letter.one_click, https, mailto) {
        (true, Some(url), _) => Some(Leave::OneClick(url.clone())),
        (_, _, Some(mailto)) => Some(Leave::Mail(mailto.clone())),
        (_, Some(url), None) => Some(Leave::Web(url.clone())),
        _ => None,
    }
}

impl Shell {
    /// Find out whether the open message is a newsletter (R9.1), off the main thread.
    pub(super) fn load_newsletter(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.reading_id else {
            self.newsletter = None;
            return;
        };
        let model = self.newsletters.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.newsletter_for_message(id) });
        cx.spawn(async move |this, cx| {
            let letter = task.await;
            this.update(cx, |this, cx| {
                if this.reading_id != Some(id) {
                    return;
                }
                // Keep a finished conversation's message; a fresh message starts over.
                let stage = match this.newsletter.take() {
                    Some(banner) if banner.message_id == id => banner.stage,
                    _ => Stage::Idle,
                };
                this.newsletter = letter.map(|letter| NewsletterBanner {
                    message_id: id,
                    letter,
                    stage,
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_newsletter_stage(&mut self, stage: Stage, cx: &mut Context<Self>) {
        if let Some(banner) = self.newsletter.as_mut() {
            banner.stage = stage;
        }
        cx.notify();
    }

    /// "Read in Feeds": first look for the site's own feed (R9.3); without one, mirror the
    /// newsletter's mail into Feeds (R9.2).
    fn read_newsletter_in_feeds(&mut self, cx: &mut Context<Self>) {
        let Some(letter) = self.newsletter.as_ref().map(|banner| banner.letter.clone()) else {
            return;
        };
        self.set_newsletter_stage(Stage::Looking, cx);
        let model = self.newsletters.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.newsletter_site_feed(&letter) });
        cx.spawn(async move |this, cx| {
            let found = task.await;
            this.update(cx, |this, cx| match found {
                Some(candidate) => this.set_newsletter_stage(Stage::SiteFeed(candidate), cx),
                None => this.read_mail_in_feeds(cx),
            })
            .ok();
        })
        .detach();
    }

    /// Read the newsletter's mail in Feeds, as a source of its own (R9.2).
    fn read_mail_in_feeds(&mut self, cx: &mut Context<Self>) {
        let Some(letter) = self.newsletter.as_ref().map(|banner| banner.letter.clone()) else {
            return;
        };
        self.set_newsletter_stage(Stage::Working("Adding to Feeds…"), cx);
        let model = self.newsletters.clone();
        let name = letter.name.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { model.read_in_feeds(&letter) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let stage = match result {
                    Ok(_) => Stage::Done(tr!("{name} is in Feeds. Its feed settings can archive new issues from the Inbox.", name = name)),
                    Err(error) => Stage::Done(tr!("Couldn't add it to Feeds: {error}", error = error)),
                };
                this.set_newsletter_stage(stage, cx);
                this.feeds.update(cx, |feeds, cx| feeds.load_sources(cx));
                this.load_newsletter(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Follow the site's feed instead (R9.3), then offer to leave the mailing list.
    fn follow_newsletter_site(&mut self, candidate: Candidate, cx: &mut Context<Self>) {
        self.set_newsletter_stage(Stage::Working("Subscribing…"), cx);
        let model = self.newsletters.clone();
        let task = cx.background_executor().spawn_guarded(async move {
            model.subscribe(&candidate.url, candidate.title.clone(), None)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.feeds.update(cx, |feeds, cx| feeds.load_sources(cx));
                    let can_leave = this
                        .newsletter
                        .as_ref()
                        .is_some_and(|banner| leave_by(&banner.letter).is_some());
                    this.set_newsletter_stage(
                        if can_leave {
                            Stage::ConfirmUnsubscribe
                        } else {
                            Stage::Done(tr("Subscribed to its feed in Feeds.").into())
                        },
                        cx,
                    );
                }
                Err(error) => {
                    this.set_newsletter_stage(
                        Stage::Done(tr!("Couldn't subscribe: {error}", error = error)),
                        cx,
                    );
                }
            })
            .ok();
        })
        .detach();
    }

    /// Leave the list the way it asks (D5.1): one-click POST, an email to send, or its page.
    fn unsubscribe_newsletter(&mut self, cx: &mut Context<Self>) {
        let Some((message_id, letter)) = self
            .newsletter
            .as_ref()
            .filter(|banner| matches!(banner.stage, Stage::ConfirmUnsubscribe))
            .map(|banner| (banner.message_id, banner.letter.clone()))
        else {
            return;
        };
        match leave_by(&letter) {
            Some(Leave::OneClick(url)) => {
                self.set_newsletter_stage(Stage::Working("Unsubscribing…"), cx);
                let model = self.newsletters.clone();
                let task = cx
                    .background_executor()
                    .spawn_guarded(async move { model.unsubscribe_one_click(&url) });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |this, cx| {
                        if this.newsletter.as_ref().map(|banner| banner.message_id)
                            != Some(message_id)
                        {
                            return;
                        }
                        this.set_newsletter_stage(
                            Stage::Done(match result {
                                Ok(()) => tr!(
                                    "Unsubscribed from {name}. Mail already sent may still arrive.",
                                    name = letter.name
                                ),
                                Err(error) => tr!("Couldn't unsubscribe: {error}", error = error),
                            }),
                            cx,
                        );
                    })
                    .ok();
                })
                .detach();
            }
            Some(Leave::Mail(target)) => {
                if let Some(mut draft) = snail_core::newsletter::mailto_draft(&target) {
                    draft.from_addr = self.mail.parsed(message_id).and_then(|parsed| {
                        self.mail
                            .from_for_message(self.mail.account_of(message_id), &parsed)
                    });
                    crate::compose::open(self.mail.clone(), draft, cx);
                    self.set_newsletter_stage(
                        Stage::Done(tr("Send the email in Compose to unsubscribe.").into()),
                        cx,
                    );
                }
            }
            Some(Leave::Web(url)) => {
                cx.open_url(&url);
                self.set_newsletter_stage(
                    Stage::Done(
                        tr("The sender's unsubscribe page is open in your browser.").into(),
                    ),
                    cx,
                );
            }
            None => {}
        }
    }

    fn open_newsletter_in_feeds(
        &mut self,
        feed_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = WorkspaceMode::Feeds;
        self.feeds.update(cx, |feeds, cx| {
            feeds.show_source(crate::feeds_view::Source::Feed(feed_id), window, cx)
        });
        cx.notify();
    }

    /// The banner under the message header, when the open message is a newsletter.
    pub(super) fn newsletter_banner(
        &self,
        palette: &snail_ui::theme::Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let banner = self
            .newsletter
            .as_ref()
            .filter(|banner| Some(banner.message_id) == self.reading_id)?;
        let letter = &banner.letter;
        let leave = leave_by(letter);
        let feeds = crate::settings::feeds_enabled(cx);
        if !feeds && leave.is_none() {
            return None;
        }
        let button = |id: &'static str, label: SharedString, primary: bool| {
            div()
                .id(id)
                .h(px(28.0))
                .px_3()
                .flex()
                .items_center()
                .rounded(px(palette.radii.button))
                .when(primary, |this| {
                    this.bg(style::color(palette.colors.accent_fill))
                })
                .when(!primary, |this| {
                    this.border_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .bg(style::color(palette.colors.card))
                })
                .cursor_pointer()
                .child(style::text(
                    label,
                    if primary {
                        TextRole::ButtonLabelFilled
                    } else {
                        TextRole::ButtonLabel
                    },
                    cx,
                ))
        };
        let issues = trn!(
            letter.messages,
            "{count} issue in your mail",
            "{count} issues in your mail"
        );
        let (title, detail): (String, String) = match &banner.stage {
            Stage::Idle => (
                tr!("Newsletter · {name}", name = letter.name),
                match (feeds, letter.feed_id) {
                    (false, _) => issues.clone(),
                    (true, Some(_)) => tr!("{issues}. You read it in Feeds.", issues = issues),
                    (true, None) => tr!(
                        "{issues}. Read it in Feeds, next to your news.",
                        issues = issues
                    ),
                },
            ),
            Stage::Looking => (
                tr!("Newsletter · {name}", name = letter.name),
                tr("Looking for a feed on its site…").into(),
            ),
            Stage::SiteFeed(candidate) => (
                tr!("{name} has a feed", name = letter.name),
                tr!(
                    "Following {feed} brings the same posts to Feeds without the email.",
                    feed = candidate.title.as_deref().unwrap_or(&candidate.url)
                ),
            ),
            Stage::ConfirmUnsubscribe => (
                tr!("Unsubscribe from {name}?", name = letter.name),
                match &leave {
                    Some(Leave::OneClick(_)) => {
                        tr("Snail tells the sender directly. No email is sent and no page opens.")
                            .into()
                    }
                    Some(Leave::Mail(_)) => {
                        tr("Snail opens the unsubscribe email in Compose for you to send.").into()
                    }
                    Some(Leave::Web(url)) => tr!(
                        "Opens the sender's unsubscribe page in your browser: {site}",
                        site = host_of(url)
                    ),
                    None => String::new(),
                },
            ),
            Stage::Working(text) => (
                tr!("Newsletter · {name}", name = letter.name),
                (*text).into(),
            ),
            Stage::Done(text) => (tr!("Newsletter · {name}", name = letter.name), text.clone()),
        };
        let mut actions = div().flex().flex_wrap().gap_2();
        match &banner.stage {
            Stage::Idle | Stage::Done(_) => {
                if feeds {
                    actions = match letter.feed_id {
                        Some(feed_id) => actions.child(
                            button("newsletter-open", tr("Open in Feeds").into(), true).on_press(
                                cx.listener(move |this, _, window, cx| {
                                    this.open_newsletter_in_feeds(feed_id, window, cx)
                                }),
                            ),
                        ),
                        None => actions.child(
                            button("newsletter-read", tr("Read in Feeds").into(), true).on_press(
                                cx.listener(|this, _, _, cx| this.read_newsletter_in_feeds(cx)),
                            ),
                        ),
                    };
                }
                if leave.is_some() {
                    actions = actions.child(
                        button("newsletter-unsubscribe", tr("Unsubscribe").into(), false).on_press(
                            cx.listener(|this, _, _, cx| {
                                this.set_newsletter_stage(Stage::ConfirmUnsubscribe, cx)
                            }),
                        ),
                    );
                }
            }
            Stage::SiteFeed(candidate) => {
                let candidate = candidate.clone();
                actions = actions
                    .child(
                        button("newsletter-follow", tr("Follow its feed").into(), true).on_press(
                            cx.listener(move |this, _, _, cx| {
                                this.follow_newsletter_site(candidate.clone(), cx)
                            }),
                        ),
                    )
                    .child(
                        button(
                            "newsletter-mail",
                            tr("Read the email in Feeds").into(),
                            false,
                        )
                        .on_press(cx.listener(|this, _, _, cx| this.read_mail_in_feeds(cx))),
                    );
            }
            Stage::ConfirmUnsubscribe => {
                actions = actions
                    .child(
                        button(
                            "newsletter-confirm",
                            match leave {
                                Some(Leave::Mail(_)) => tr("Write the email").into(),
                                Some(Leave::Web(_)) => tr("Open the page").into(),
                                _ => tr("Unsubscribe").into(),
                            },
                            true,
                        )
                        .on_press(cx.listener(|this, _, _, cx| this.unsubscribe_newsletter(cx))),
                    )
                    .child(
                        button("newsletter-cancel", tr("Cancel").into(), false).on_press(
                            cx.listener(|this, _, _, cx| {
                                this.set_newsletter_stage(Stage::Idle, cx)
                            }),
                        ),
                    );
            }
            Stage::Looking | Stage::Working(_) => {}
        }
        Some(
            div()
                .mx_6()
                .mt_4()
                .p_4()
                .flex()
                .items_center()
                .gap_3()
                .rounded(px(palette.radii.card))
                .border_1()
                .border_color(style::color(palette.colors.border_soft))
                .bg(style::color(palette.colors.card))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(style::text(title, TextRole::EventTitle, cx))
                        .child(style::text(detail, TextRole::ReadingMeta, cx)),
                )
                .child(actions)
                .into_any_element(),
        )
    }
}

fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or(url)
        .to_string()
}

#[cfg(test)]
mod tests {
    // Not a glob: gpui's prelude has its own `test` attribute.
    use super::{Leave, Newsletter, host_of, leave_by};

    fn letter(unsubscribe: &[&str], one_click: bool) -> Newsletter {
        Newsletter {
            unsubscribe: unsubscribe
                .iter()
                .map(|target| target.to_string())
                .collect(),
            one_click,
            ..Default::default()
        }
    }

    #[test]
    fn one_click_first_then_email_then_the_web_page() {
        let both = ["mailto:u@list.test", "https://list.test/u"];
        assert!(matches!(
            leave_by(&letter(&both, true)),
            Some(Leave::OneClick(_))
        ));
        assert!(matches!(
            leave_by(&letter(&both, false)),
            Some(Leave::Mail(_))
        ));
        assert!(matches!(
            leave_by(&letter(&["https://list.test/u"], false)),
            Some(Leave::Web(_))
        ));
        assert!(leave_by(&letter(&[], false)).is_none());
        assert_eq!(host_of("https://list.test/u?x=1"), "list.test");
    }
}
