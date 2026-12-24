//! Settings → General → Internet connection (backlogv2 S7.9): the computer's proxy, a SOCKS proxy
//! for everything, or none.

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::proxy::{ProxyMode, ProxySettings, parse_socks};
use snail_ui::text::TextRole;

use super::button;
use crate::style;

pub struct NetworkPane {
    settings: ProxySettings,
    address: Entity<InputState>,
    status: Option<String>,
    checks: u64,
    _enter: Subscription,
}

impl NetworkPane {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = crate::settings::proxy(cx);
        let address = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1:9050")
                .default_value(settings.socks.clone())
        });
        let enter = cx.subscribe(&address, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.use_socks(cx);
            }
        });
        // An unusable address stops all traffic, so say so as soon as the pane is opened.
        let status = (settings.mode == ProxyMode::Socks)
            .then(|| parse_socks(&settings.socks).err())
            .flatten()
            .map(|error| tr!("Snail is offline. {error}", error = error));
        Self {
            settings,
            address,
            status,
            checks: 0,
            _enter: enter,
        }
    }

    fn choose(&mut self, mode: ProxyMode, cx: &mut Context<Self>) {
        self.settings.mode = mode;
        self.save(cx);
    }

    fn use_socks(&mut self, cx: &mut Context<Self>) {
        let typed = self.address.read(cx).value().trim().to_string();
        if let Err(error) = parse_socks(&typed) {
            self.status = Some(format!("{error}"));
            cx.notify();
            return;
        }
        self.settings.socks = typed;
        self.choose(ProxyMode::Socks, cx);
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = crate::settings::set_proxy(&self.settings, cx) {
            self.status = Some(tr!(
                "This was not saved. {error}",
                error = words::error_text(&error)
            ));
            cx.notify();
            return;
        }
        self.status = Some(tr("Checking the connection…").into());
        self.checks += 1;
        let check = self.checks;
        let task = cx
            .background_executor()
            .spawn_guarded(async { snail_services::network::is_online() });
        cx.spawn(async move |this, cx| {
            let online = task.await;
            this.update(cx, |this, cx| {
                if this.checks == check {
                    this.status = Some(
                        if online {
                            "Saved. Snail can reach the internet this way."
                        } else {
                            "Saved, but Snail could not reach the internet this way."
                        }
                        .into(),
                    );
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

impl Render for NetworkPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let mode = self.settings.mode;
        let choice = |label: &'static str, this: ProxyMode| {
            button(label, palette, cx).when(mode == this, |button| {
                button.bg(style::color(palette.colors.accent_tint_deep))
            })
        };
        div()
            .mt_4()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border_soft))
            .child(style::text("Internet connection", TextRole::EventTitle, cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        choice("Use this computer’s proxy settings", ProxyMode::System).on_press(
                            cx.listener(|this, _, _, cx| this.choose(ProxyMode::System, cx)),
                        ),
                    )
                    .child(choice("No proxy", ProxyMode::Direct).on_press(
                        cx.listener(|this, _, _, cx| this.choose(ProxyMode::Direct, cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(style::text("SOCKS5 proxy", TextRole::ButtonLabel, cx))
                    .child(
                        div()
                            .w(px(220.))
                            .child(reach::field(&self.address).named("Proxy address")),
                    )
                    .child(
                        choice("Use this SOCKS proxy", ProxyMode::Socks)
                            .on_press(cx.listener(|this, _, _, cx| this.use_socks(cx))),
                    ),
            )
            .child(style::text(
                "A SOCKS proxy carries everything Snail does online: mail, calendars, feeds and \
                 images. If it stops answering, Snail stays offline and does not go around it. \
                 Finding the servers of a new account can still ask your network’s DNS.",
                TextRole::ReadingMeta,
                cx,
            ))
            .children(
                self.status
                    .clone()
                    .map(|status| style::text(status, TextRole::ReadingMeta, cx)),
            )
    }
}
