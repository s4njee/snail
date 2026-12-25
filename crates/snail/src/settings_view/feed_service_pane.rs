//! Settings → Feeds: the feed service Snail syncs with (backlog-rss R10).

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_ui::words::tr;
use snail_ui::{tr, trn, words};

use snail_ui::text::TextRole;

use super::{clickable_toggle, confirm_block, labelled_button, primary_button};
use crate::feeds_model::{FeedsModel, Login, ServiceKind, ServiceStatus};
use crate::style;

/// Connected, disconnected or synced: feeds and articles may have changed.
pub struct FeedServiceChanged;

impl EventEmitter<FeedServiceChanged> for FeedServicePane {}

pub struct FeedServicePane {
    model: FeedsModel,
    status: Option<ServiceStatus>,
    own_feeds: usize,
    /// The service being connected.
    form: Option<ServiceKind>,
    address: Entity<InputState>,
    username: Entity<InputState>,
    secret: Entity<InputState>,
    add_feeds: bool,
    busy: Option<&'static str>,
    confirm: bool,
    note: Option<String>,
}

fn feeds(count: usize) -> String {
    trn!(count, "{count} feed", "{count} feeds")
}

/// What each service calls the things to type, and where to find them.
fn hint(kind: ServiceKind) -> &'static str {
    match kind {
        ServiceKind::FreshRss => {
            "In FreshRSS, turn on API access under Settings → Authentication, then set an API password in your profile and enter that one here."
        }
        ServiceKind::Miniflux => {
            "Make an API key in Miniflux under Settings → API Keys and enter it here. Leave the username empty."
        }
        ServiceKind::Feedbin => "Your Feedbin email address and password.",
        ServiceKind::OldReader => "Your Old Reader email address and password.",
        ServiceKind::BazQux => {
            "Your BazQux Reader username and password. If you sign in there with Google, set a password first."
        }
        ServiceKind::Reader => {
            "Any other server with the Google Reader API. Enter the address its other apps use."
        }
    }
}

impl FeedServicePane {
    pub fn new(model: FeedsModel, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            model,
            status: None,
            own_feeds: 0,
            form: None,
            address: cx
                .new(|cx| InputState::new(window, cx).placeholder(tr("https://rss.example.com"))),
            username: cx
                .new(|cx| InputState::new(window, cx).placeholder(tr("Username or email address"))),
            secret: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr("Password or API key"))
                    .masked(true)
            }),
            add_feeds: false,
            busy: None,
            confirm: false,
            note: None,
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { (model.service(), model.own_feed_count()) });
        cx.spawn(async move |this, cx| {
            let (status, own_feeds) = task.await;
            this.update(cx, |this, cx| {
                match status {
                    Ok(status) => this.status = status,
                    Err(error) => this.note = Some(words::error_text(&error)),
                }
                this.own_feeds = own_feeds;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Run something slow, then show how it went.
    fn work(
        &mut self,
        label: &'static str,
        job: impl FnOnce(FeedsModel) -> anyhow::Result<Option<String>> + Send + 'static,
        done: impl FnOnce(&mut Self, bool, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(label);
        self.note = None;
        self.confirm = false;
        let model = self.model.clone();
        let task = cx
            .background_executor()
            .spawn_guarded(async move { job(model) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                let ok = result.is_ok();
                match result {
                    Ok(note) => this.note = note,
                    Err(error) => this.note = Some(words::error_text(&error)),
                }
                done(this, ok, window, cx);
                this.reload(cx);
                cx.emit(FeedServiceChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn connect(&mut self, kind: ServiceKind, window: &mut Window, cx: &mut Context<Self>) {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let login = Login {
            kind,
            base_url: text(&self.address),
            username: text(&self.username),
            secret: text(&self.secret),
        };
        let add_feeds = self.add_feeds;
        self.work(
            "Connecting. The first sync can take a minute…",
            move |model| model.connect_service(login, add_feeds),
            |this, ok, window, cx| {
                if ok {
                    this.form = None;
                    this.secret
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
            },
            window,
            cx,
        );
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.work(
            "Syncing…",
            |model| {
                model.sync_service();
                Ok(None)
            },
            |_, _, _, _| {},
            window,
            cx,
        );
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.work(
            "Disconnecting…",
            |model| {
                model.disconnect_service()?;
                Ok(Some(
                    tr("Disconnected. Your feeds are still here, fetched from their own sites.")
                        .into(),
                ))
            },
            |_, _, _, _| {},
            window,
            cx,
        );
    }

    fn connected(&self, status: &ServiceStatus, cx: &mut Context<Self>) -> Div {
        let palette = style::palette(cx);
        let who = if status.username.is_empty() {
            status.address.clone()
        } else if status.kind.home().is_some() {
            status.username.clone()
        } else {
            tr!(
                "{user} at {server}",
                user = status.username,
                server = status.address
            )
        };
        let mut facts = vec![tr!("{feeds} synced", feeds = feeds(status.feeds))];
        if status.local_feeds > 0 {
            facts.push(tr!(
                "{feeds} only in Snail",
                feeds = feeds(status.local_feeds)
            ));
        }
        facts.push(match status.last_sync_at {
            Some(at) => tr!("last synced {when}", when = crate::feeds_view::ago(at)),
            None => tr("not synced yet").into(),
        });
        if status.waiting > 0 {
            facts.push(trn!(
                status.waiting,
                "{count} change waiting to be sent",
                "{count} changes waiting to be sent"
            ));
        }
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(style::text(
                format!("{} · {who}", status.kind.label()),
                TextRole::ButtonLabel,
                cx,
            ))
            .child(style::text(facts.join(" · "), TextRole::ReadingMeta, cx))
            .when_some(status.error.clone(), |this, error| {
                this.child(
                    style::text(
                        tr!("The last sync didn’t finish. {error}", error = error),
                        TextRole::ReadingMeta,
                        cx,
                    )
                    .text_color(style::color(palette.colors.danger)),
                )
            })
            .when(self.busy.is_none() && !self.confirm, |this| {
                this.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            labelled_button("feed-service-sync".into(), "Sync now", palette, cx)
                                .on_press(
                                    cx.listener(|this, _, window, cx| this.sync(window, cx)),
                                ),
                        )
                        .child(
                            labelled_button(
                                "feed-service-disconnect".into(),
                                "Disconnect…",
                                palette,
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| {
                                this.confirm = true;
                                cx.notify();
                            })),
                        ),
                )
            })
            .when(self.confirm, |this| {
                let waiting = if status.waiting > 0 {
                    tr(" Changes waiting to be sent are dropped.")
                } else {
                    ""
                };
                this.child(confirm_block(
                    tr!("Stop syncing with {service}? Your feeds and articles stay in Snail, and nothing changes there.{waiting}", service = status.kind.label(), waiting = waiting),
                    labelled_button("feed-service-yes".into(), "Disconnect", palette, cx)
                        .on_press(cx.listener(|this, _, window, cx| this.disconnect(window, cx))),
                    labelled_button("feed-service-no".into(), "Cancel", palette, cx).on_press(
                        cx.listener(|this, _, _, cx| {
                            this.confirm = false;
                            cx.notify();
                        }),
                    ),
                    palette,
                    cx,
                ))
            })
    }

    fn form(&self, kind: ServiceKind, cx: &mut Context<Self>) -> Div {
        let palette = style::palette(cx);
        let field = |label: &'static str, input: &Entity<InputState>, cx: &App| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().w(px(90.0)).flex_none().child(style::text(
                    label,
                    TextRole::ButtonLabel,
                    cx,
                )))
                .child(div().w(px(340.0)).child(reach::field(input).named(label)))
        };
        let add_feeds = self.add_feeds;
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div().flex().flex_wrap().gap_2().children(
                    ServiceKind::ALL
                        .into_iter()
                        .enumerate()
                        .map(|(index, choice)| {
                            super::filters_pane::FiltersPane::chip(
                                ("feed-service-kind", index),
                                choice.label().into(),
                                choice == kind,
                                cx,
                            )
                            .on_press(cx.listener(
                                move |this: &mut Self, _, _, cx| {
                                    this.form = Some(choice);
                                    this.note = None;
                                    cx.notify();
                                },
                            ))
                        }),
                ),
            )
            .child(style::text(hint(kind), TextRole::ReadingMeta, cx))
            .when(kind.home().is_none(), |this| {
                this.child(field("Address", &self.address, cx))
            })
            .child(field("Username", &self.username, cx))
            .child(field(
                if kind == ServiceKind::Miniflux {
                    "API key"
                } else {
                    "Password"
                },
                &self.secret,
                cx,
            ))
            .when(self.own_feeds > 0, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(clickable_toggle(
                            "feed-service-add-feeds",
                            add_feeds,
                            "Add my feeds to the service",
                            cx.listener(|this, _, _, cx| {
                                this.add_feeds = !this.add_feeds;
                                cx.notify();
                            }),
                            palette,
                        ))
                        .child(style::text(
                            if kind == ServiceKind::Reader {
                                tr!("Also add my {feeds} to it", feeds = feeds(self.own_feeds))
                            } else {
                                tr!(
                                    "Also add my {feeds} to {service}",
                                    feeds = feeds(self.own_feeds),
                                    service = kind.label()
                                )
                            },
                            TextRole::ButtonLabel,
                            cx,
                        )),
                )
            })
            .when(self.busy.is_none(), |this| {
                this.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(primary_button("Connect", palette, cx).on_press(
                            cx.listener(move |this, _, window, cx| this.connect(kind, window, cx)),
                        ))
                        .child(
                            labelled_button("feed-service-cancel".into(), "Cancel", palette, cx)
                                .h(px(34.0))
                                .on_press(cx.listener(|this, _, window, cx| {
                                    this.form = None;
                                    this.note = None;
                                    this.secret
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                    cx.notify();
                                })),
                        ),
                )
            })
    }
}

impl Render for FeedServicePane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let body = match (&self.status, self.form) {
            (Some(status), _) => self.connected(status, cx),
            (None, Some(kind)) => self.form(kind, cx),
            (None, None) => div().flex().child(
                labelled_button(
                    "feed-service-connect".into(),
                    "Connect a service…",
                    palette,
                    cx,
                )
                .on_press(cx.listener(|this, _, _, cx| {
                    this.form = Some(ServiceKind::FreshRss);
                    this.note = None;
                    this.reload(cx);
                    cx.notify();
                })),
            ),
        };
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Feed service", TextRole::EventTitle, cx))
            .when(self.status.is_none(), |this| {
                this.child(style::text(
                    "Sync feeds, read articles and stars with the service your phone’s reader uses. Feeds the service has are then read from it. The rest stay as they are.",
                    TextRole::ReadingMeta,
                    cx,
                ))
            })
            .child(body)
            .children(
                self.busy
                    .map(str::to_string)
                    .or_else(|| self.note.clone())
                    .map(|note| style::text(note, TextRole::ReadingMeta, cx)),
            )
    }
}
