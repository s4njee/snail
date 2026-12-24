use super::*;
use crate::style::px;
use snail_services::remote_search::{Hit, Listing, Target, unsupported};
use snail_ui::words::tr;
use snail_ui::{tr, words};

#[derive(Default)]
pub(super) struct RemoteSearch {
    target: Option<Target>,
    hits: Vec<Hit>,
    next: Option<String>,
    limited: bool,
    loading: bool,
    error: Option<String>,
}

impl Shell {
    fn request_server_search(&mut self, target: Target, more: bool, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        if search.remote.loading {
            return;
        }
        let next = if more {
            search.remote.next.clone()
        } else {
            None
        };
        if !more {
            search.remote = RemoteSearch::default();
        }
        search.remote.target = Some(target.clone());
        search.remote.loading = true;
        search.remote.error = None;
        let generation = self.remote_search_generation;
        let task = self
            .sync
            .read(cx)
            .search_remote(target, search.criteria.clone(), next, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.remote_search_generation != generation {
                    return;
                }
                let Some(search) = this.search.as_mut() else {
                    return;
                };
                search.remote.loading = false;
                match result {
                    Ok(Listing {
                        hits,
                        next,
                        limited,
                    }) => {
                        for hit in hits {
                            if !search
                                .remote
                                .hits
                                .iter()
                                .any(|earlier| earlier.key == hit.key)
                            {
                                search.remote.hits.push(hit);
                            }
                        }
                        search.remote.next = next;
                        search.remote.limited = limited;
                    }
                    Err(error) => search.remote.error = Some(format!("{error}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn server_search_panel(
        &self,
        palette: &snail_ui::theme::Theme,
        search: &SearchResults,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut targets = self.sync.read(cx).search_targets();
        if let Some(folder) = search.criteria.mailbox_id {
            targets.retain(|target| {
                self.mailboxes
                    .iter()
                    .any(|row| row.id == folder && row.account_id == target.account)
            });
        }
        if targets.is_empty() {
            return div().into_any_element();
        }
        let state = &search.remote;
        if state.target.is_none() && search.browsing && search.coverage == Some(Coverage::Complete)
        {
            return div().into_any_element();
        }
        let title = if let Some(target) = &state.target {
            tr!(
                "{account} · Server results",
                account = target.provider.label()
            )
        } else {
            tr("Look beyond locally stored mail").into()
        };
        let note = if state.loading {
            "Searching the server…"
        } else if state.error.is_some() {
            "The server search didn’t finish."
        } else if state.target.is_none() {
            "Only searches you start are sent to the provider."
        } else if state.hits.is_empty() && state.next.is_none() {
            "No additional matches on the server."
        } else if state.hits.is_empty() {
            "This page matched locally stored mail. More server pages are available."
        } else if state.limited {
            "Showing a limited set of matches. Narrow your query for more precise results."
        } else {
            "Open a result to read it. Nothing is saved to Snail."
        };
        div()
            .id("server-search")
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text(title, TextRole::ButtonLabel, cx))
            .child(style::text(note, TextRole::ReadingMeta, cx))
            .when_some(state.error.as_ref(), |this, error| {
                this.child(style::text(error.clone(), TextRole::ReadingMeta, cx))
            })
            .when(!state.loading, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .children(targets.iter().filter_map(|target| {
                            let why = unsupported(&search.criteria, target.provider);
                            if let Some(why) = why {
                                if matches!(
                                    search.criteria.smart,
                                    Some(
                                        crate::mail_model::SmartMailbox::Blocked
                                            | crate::mail_model::SmartMailbox::Snoozed
                                            | crate::mail_model::SmartMailbox::FollowUp
                                    )
                                ) {
                                    return None;
                                }
                                return Some(
                                    style::text(why, TextRole::ReadingMeta, cx).into_any_element(),
                                );
                            }
                            let label = if targets
                                .iter()
                                .filter(|t| t.provider == target.provider)
                                .count()
                                > 1
                            {
                                tr!(
                                    "Search {account} · {address}",
                                    account = target.provider.label(),
                                    address = target.address
                                )
                            } else {
                                tr!("Search {account}", account = target.provider.label())
                            };
                            let target = target.clone();
                            Some(
                                crate::message_actions::button(
                                    ("remote-search", target.account as u64),
                                    label,
                                    cx,
                                )
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    this.request_server_search(target.clone(), false, cx)
                                }))
                                .into_any_element(),
                            )
                        })),
                )
            })
            .when(!state.hits.is_empty(), |this| {
                this.child(
                    div()
                        .id("remote-search-hits")
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .children(state.hits.iter().enumerate().map(|(i, hit)| {
                            let target = state.target.clone().expect("hits belong to a server");
                            let key = hit.key.clone();
                            let date = hit
                                .epoch
                                .map(|date| {
                                    words::date(
                                        &snail_core::months::date_of(
                                            date,
                                            crate::mail_model::local_zone(),
                                        ),
                                        "%b %-d, %Y",
                                    )
                                })
                                .unwrap_or_default();
                            let mut detail = hit
                                .from
                                .clone()
                                .unwrap_or_else(|| tr("(Unknown sender)").into());
                            for part in [hit.folder.as_deref(), Some(date.as_str())]
                                .into_iter()
                                .flatten()
                                .filter(|part| !part.is_empty())
                            {
                                detail.push_str(" · ");
                                detail.push_str(part);
                            }
                            div()
                                .id(("remote-search-hit", i))
                                .px_2()
                                .py_2()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .cursor_pointer()
                                .rounded(px(palette.radii.button))
                                .hover(|this| this.bg(style::color(palette.colors.sunken)))
                                .child(
                                    style::text(
                                        hit.subject
                                            .clone()
                                            .unwrap_or_else(|| tr("(No subject)").into()),
                                        TextRole::RowSubjectRead,
                                        cx,
                                    )
                                    .truncate(),
                                )
                                .child(style::text(detail, TextRole::ReadingMeta, cx).truncate())
                                .on_press(cx.listener(move |this, _, _, cx| {
                                    let task = this.sync.read(cx).open_remote(
                                        target.clone(),
                                        key.clone(),
                                        cx,
                                    );
                                    crate::local_message::open_remote(task, this.mail.clone(), cx);
                                }))
                        })),
                )
            })
            .when_some(
                state
                    .target
                    .as_ref()
                    .filter(|_| state.next.is_some() && !state.loading),
                |this, target| {
                    let target = target.clone();
                    this.child(
                        crate::message_actions::button(
                            "search-remote-more",
                            "More server results",
                            cx,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.request_server_search(target.clone(), true, cx)
                        })),
                    )
                },
            )
            .into_any_element()
    }
}

impl Shell {
    pub(super) fn dismiss_search_suggestions(&mut self, cx: &mut Context<Self>) {
        self.suggestion_generation = self.suggestion_generation.wrapping_add(1);
        self.search_suggestions = None;
        cx.notify();
    }

    pub(super) fn request_search_suggestions(&mut self, cx: &mut Context<Self>) {
        self.dismiss_search_suggestions(cx);
        let query = self.search_query.clone();
        let Some(context) = snail_ui::search::suggestion_context(&query) else {
            return;
        };
        let generation = self.suggestion_generation;
        let account = self
            .search
            .as_ref()
            .and_then(|search| search.criteria.mailbox_id)
            .and_then(|id| self.mailboxes.iter().find(|mailbox| mailbox.id == id))
            .map(|mailbox| mailbox.account_id);
        let mail = self.mail.clone();
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            executor.timer(Duration::from_millis(140)).await;
            if !this
                .update(cx, |this, _| this.suggestion_generation == generation)
                .unwrap_or(false)
            {
                return;
            }
            let results = executor
                .spawn(async move { mail.search_suggestions(&context, account) })
                .await;
            this.update(cx, |this, cx| {
                if this.suggestion_generation == generation && this.search_query == query {
                    this.search_suggestions = Some((query, results));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn suggestions_panel(
        &self,
        hits: &[snail_ui::search::Suggestion],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = style::palette(cx);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_1()
            .bg(style::color(palette.colors.chrome))
            .rounded(px(palette.radii.card))
            .child(style::text("Suggestions", TextRole::SectionLabel, cx))
            .children(hits.iter().enumerate().map(|(i, hit)| {
                let query = hit.query.clone();
                let text = hit
                    .detail
                    .as_ref()
                    .map(|detail| format!("{} · {detail}", hit.label))
                    .unwrap_or_else(|| hit.label.clone());
                div()
                    .id(("search-suggestion", i))
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(palette.radii.button))
                    .cursor_pointer()
                    .hover(|this| this.bg(style::color(palette.colors.sunken)))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(style::text(text, TextRole::ButtonLabel, cx).truncate()),
                    )
                    .child(style::text(hit.kind, TextRole::ReadingMeta, cx))
                    .on_press(cx.listener(move |this, _, window, cx| {
                        this.dismiss_search_suggestions(cx);
                        this.person_narrow = None;
                        this.search_input.update(cx, |state, cx| {
                            state.set_value(query.clone(), window, cx);
                        });
                        this.search_query = query.clone();
                        this.run_search(cx);
                    }))
            }))
            .into_any_element()
    }
}
