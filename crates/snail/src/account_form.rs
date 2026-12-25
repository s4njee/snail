//! Shared IMAP account form for Settings and first run.
use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use snail_ui::words;
use snail_ui::words::tr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::*;
use snail_services::imap_account::{
    self, Connected, Endpoint, MailServers, Preset, Settings, TlsMode,
};
use snail_services::pinned_tls::{self, TrustedCertificate, UntrustedCertificate};
use snail_services::thunderbird;
use snail_ui::text::TextRole;

use crate::{certificate, style, sync_model::SyncHub};

pub struct MailConnected(pub Connected);
impl EventEmitter<MailConnected> for AccountForm {}

struct ServerInputs {
    host: Entity<InputState>,
    port: Entity<InputState>,
    username: Entity<InputState>,
    tls: TlsMode,
}
impl ServerInputs {
    fn new(
        port: &'static str,
        tls: TlsMode,
        window: &mut Window,
        cx: &mut Context<AccountForm>,
    ) -> Self {
        Self {
            host: field("Hostname", "", false, window, cx),
            port: field("Port", port, false, window, cx),
            username: field(
                "Username (defaults to email address)",
                "",
                false,
                window,
                cx,
            ),
            tls,
        }
    }

    fn fill(&mut self, endpoint: Endpoint, window: &mut Window, cx: &mut Context<AccountForm>) {
        fill(&self.host, endpoint.host, window, cx);
        fill(&self.port, endpoint.port.to_string(), window, cx);
        fill(&self.username, endpoint.username, window, cx);
        self.tls = endpoint.security;
    }

    fn read(&self, address: &str, cx: &App) -> anyhow::Result<Endpoint> {
        let username = read(&self.username, cx);
        Ok(Endpoint {
            host: read(&self.host, cx).trim().to_string(),
            port: read(&self.port, cx)
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("Enter a port number from 1 to 65535."))?,
            username: if username.trim().is_empty() {
                address.to_string()
            } else {
                username.trim().to_string()
            },
            security: self.tls,
        })
    }
}

pub struct AccountForm {
    hub: Entity<SyncHub>,
    onboarding: bool,
    reconnect: Option<(i64, String)>,
    preset: Preset,
    address: Entity<InputState>,
    password: Entity<InputState>,
    client_id: Entity<InputState>,
    bridge_certificate: Option<String>,
    trusted: Vec<TrustedCertificate>,
    /// Presented by a server and waiting for the user to look at it.
    untrusted: Option<UntrustedCertificate>,
    imap: ServerInputs,
    smtp: ServerInputs,
    /// Accounts found in Thunderbird, and the one this form is filled in from.
    thunderbird: Vec<thunderbird::Account>,
    from_thunderbird: Option<thunderbird::Account>,
    expanded: bool,
    busy: bool,
    notice: Option<String>,
    error: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
}

impl AccountForm {
    pub fn new(
        hub: Entity<SyncHub>,
        onboarding: bool,
        reconnect: Option<(i64, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = reconnect
            .as_ref()
            .map(|(_, address)| address.as_str())
            .unwrap_or_default();
        let mut this = Self {
            hub,
            onboarding,
            reconnect: reconnect.clone(),
            preset: Preset::Other,
            address: field("name@example.com", initial, false, window, cx),
            password: field("Password or app password", "", true, window, cx),
            client_id: field(
                "Microsoft Entra application (client) ID",
                "",
                false,
                window,
                cx,
            ),
            bridge_certificate: None,
            trusted: Vec::new(),
            untrusted: None,
            imap: ServerInputs::new("993", TlsMode::Implicit, window, cx),
            smtp: ServerInputs::new("587", TlsMode::StartTls, window, cx),
            thunderbird: Vec::new(),
            from_thunderbird: None,
            expanded: false,
            busy: false,
            notice: None,
            error: None,
            cancel: None,
        };
        if let Some((id, _)) = reconnect {
            let accounts = this.hub.read(cx).reminder_accounts();
            match Settings::load(accounts.store(), id) {
                Ok(settings) => {
                    this.preset = settings.preset;
                    this.expanded = matches!(this.preset, Preset::Other);
                    this.imap.fill(settings.servers.imap, window, cx);
                    this.smtp.fill(settings.servers.smtp, window, cx);
                    this.bridge_certificate = settings.bridge_certificate;
                    this.trusted = settings.trusted;
                    if let Some(client) = settings.microsoft_client_id {
                        fill(&this.client_id, client, window, cx);
                    }
                }
                Err(error) => this.error = Some(words::error_text(&error)),
            }
        } else if onboarding {
            this.find_thunderbird(cx);
        }
        this
    }

    /// Offer the accounts of a Thunderbird on this computer (backlogv2 S6.1).
    fn find_thunderbird(&mut self, cx: &mut Context<Self>) {
        let task = cx.background_executor().spawn_guarded(async move {
            let accounts = thunderbird::default_profile()
                .and_then(|folder| thunderbird::read(&folder).ok())
                .map(|profile| profile.accounts)
                .unwrap_or_default();
            anyhow::Ok(accounts)
        });
        cx.spawn(async move |this, cx| {
            let accounts = task.await.unwrap_or_default();
            this.update(cx, |this, cx| {
                this.thunderbird = accounts;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Fill the form in from a Thunderbird account. The password stays to be typed.
    pub fn use_thunderbird(
        &mut self,
        account: &thunderbird::Account,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.reconnect.is_some() {
            return;
        }
        fill(&self.address, account.address.clone(), window, cx);
        self.choose(Preset::for_address(&account.address), window, cx);
        if self.preset == Preset::Other
            && let Some(servers) = account.servers.clone()
        {
            self.apply(servers, window, cx);
            self.expanded = true;
        }
        self.notice = Some(tr("Filled in from Thunderbird. Enter the password to connect.").into());
        self.from_thunderbird = Some(account.clone());
        cx.notify();
    }

    pub fn choose(&mut self, preset: Preset, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.reconnect.is_some() {
            return;
        }
        self.preset = preset;
        fill(&self.password, String::new(), window, cx);
        self.notice = None;
        self.error = None;
        self.untrusted = None;
        self.expanded = false;
        let address = read(&self.address, cx);
        self.apply(
            preset.suggested(address.trim()).unwrap_or_else(|| {
                MailServers::new(
                    "",
                    ("", 993, TlsMode::Implicit),
                    ("", 587, TlsMode::StartTls),
                )
            }),
            window,
            cx,
        );
        cx.notify();
    }

    fn apply(&mut self, servers: MailServers, window: &mut Window, cx: &mut Context<Self>) {
        self.imap.fill(servers.imap, window, cx);
        self.smtp.fill(servers.smtp, window, cx);
    }

    fn discover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let address = read(&self.address, cx).trim().to_string();
        self.error = None;
        self.notice = Some(tr("Looking up your mail provider…").into());
        self.busy = true;
        let lookup = cx
            .background_executor()
            .spawn_guarded(async move { imap_account::discover(&address) });
        cx.spawn_in(window, async move |this, cx| {
            let result = lookup.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.notice = None;
                match result {
                    Ok((preset, Some(servers))) => {
                        this.apply(servers, window, cx);
                        if this.preset != preset { fill(&this.password, String::new(), window, cx); }
                        this.preset = preset;
                        this.expanded = true;
                        this.notice = Some(tr("Settings found. Review the server names before connecting.").into());
                    }
                    Ok((_, None)) => {
                        this.expanded = true;
                        this.notice = Some(tr("No complete settings were found. Enter the servers listed by your provider.").into());
                    }
                    Err(error) => this.error = Some(words::error_text(&error)),
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    fn choose_certificate(&mut self, cx: &mut Context<Self>) {
        let pick = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr("Choose Bridge certificate").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = match pick.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        cx.background_executor()
                            .spawn_guarded(
                                async move { Settings::import_bridge_certificate(&path) },
                            )
                            .await
                            .map(Some)
                    } else {
                        Ok(None)
                    }
                }
                Ok(Ok(None)) => Ok(None),
                _ => Err(anyhow::anyhow!(
                    "Could not open a file picker for the Bridge certificate."
                )),
            };
            this.update(cx, |this, cx| {
                match result {
                    Ok(Some(certificate)) => {
                        this.bridge_certificate = Some(certificate);
                        this.error = None;
                    }
                    Ok(None) => {}
                    Err(error) => this.error = Some(words::error_text(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let address = self
            .reconnect
            .as_ref()
            .map(|(_, address)| address.clone())
            .unwrap_or_else(|| read(&self.address, cx).trim().into());
        let servers = if self.preset == Preset::Microsoft
            || (self.preset != Preset::Other && !self.expanded && self.reconnect.is_none())
        {
            Ok(self.preset.suggested(&address).unwrap())
        } else {
            self.imap.read(&address, cx).and_then(|imap| {
                self.smtp
                    .read(&address, cx)
                    .map(|smtp| MailServers { imap, smtp })
            })
        };
        let servers = match servers {
            Ok(servers) => servers,
            Err(error) => {
                self.error = Some(words::error_text(&error));
                cx.notify();
                return;
            }
        };
        let client_id = read(&self.client_id, cx);
        let settings = Settings {
            preset: self.preset,
            servers,
            bridge_certificate: self.bridge_certificate.clone(),
            trusted: self.trusted.clone(),
            microsoft_client_id: (!client_id.trim().is_empty()).then_some(client_id),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.busy = true;
        self.error = None;
        self.untrusted = None;
        self.notice = Some(if self.preset == Preset::Microsoft {
            tr("Complete sign-in in your browser. Snail will check incoming and outgoing mail access.")
        } else {
            tr("Checking sign-in on both mail servers…")
        }.into());
        let password = read(&self.password, cx);
        let reconnect = self.reconnect.as_ref().map(|(id, _)| *id);
        let task = self.hub.update(cx, |hub, cx| {
            hub.connect_imap(
                address,
                settings,
                password,
                reconnect,
                self.onboarding,
                cancel,
                cx,
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.cancel = None;
                this.notice = None;
                match result {
                    Ok(connected) => {
                        fill(&this.password, String::new(), window, cx);
                        // Its names and signatures come along; what is already here stays.
                        if let Some(from) = this.from_thunderbird.take()
                            && from.address.eq_ignore_ascii_case(&connected.address)
                        {
                            let accounts = this.hub.read(cx).reminder_accounts();
                            if let Err(error) = thunderbird::import_identities(
                                accounts.store(),
                                connected.id,
                                &from.identities,
                            ) {
                                log::warn!("could not import Thunderbird signatures: {error:#}");
                            }
                        }
                        cx.emit(MailConnected(connected));
                    }
                    Err(error) => match error.downcast_ref::<UntrustedCertificate>() {
                        Some(untrusted) => this.untrusted = Some(untrusted.clone()),
                        None => {
                            let message = words::error_text(&error);
                            if message != tr("Sign-in was cancelled.") {
                                this.error = Some(message);
                            }
                        }
                    },
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn toggle_security(&mut self, inbound: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let field = if inbound {
            &mut self.imap
        } else {
            &mut self.smtp
        };
        field.tls = match field.tls {
            TlsMode::Implicit => TlsMode::StartTls,
            TlsMode::StartTls => TlsMode::Implicit,
        };
        cx.notify();
    }

    fn servers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut content = div().flex().flex_col().gap_3();
        for (inbound, fields) in [(true, &self.imap), (false, &self.smtp)] {
            content = content.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(style::text(
                        if inbound {
                            "Incoming (IMAP)"
                        } else {
                            "Outgoing (SMTP)"
                        },
                        TextRole::SectionLabel,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().flex_1().child(reach::field(&fields.host).named(
                                if inbound {
                                    "Incoming mail server"
                                } else {
                                    "Outgoing mail server"
                                },
                            )))
                            .child(div().w(px(76.0)).child(reach::field(&fields.port).named(
                                if inbound {
                                    "Incoming port"
                                } else {
                                    "Outgoing port"
                                },
                            )))
                            .child(
                                button(
                                    if inbound { "imap-tls" } else { "smtp-tls" },
                                    match fields.tls {
                                        TlsMode::Implicit => "TLS",
                                        TlsMode::StartTls => "STARTTLS",
                                    },
                                    cx,
                                )
                                .on_press(cx.listener(
                                    move |this, _, _, cx| this.toggle_security(inbound, cx),
                                )),
                            ),
                    )
                    .child(reach::field(&fields.username).named(if inbound {
                        "Incoming username"
                    } else {
                        "Outgoing username"
                    })),
            );
        }
        content
    }
}

impl Drop for AccountForm {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Render for AccountForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let mut content =
            div()
                .id("mail-account-form")
                .flex()
                .flex_col()
                .gap_3()
                .when(self.reconnect.is_none(), |this| {
                    this.child(div().flex().flex_wrap().gap_2().children(Preset::ALL.map(
                        |preset| {
                            button(
                                format!("account-preset-{}", preset.name()),
                                preset.name(),
                                cx,
                            )
                            .when(preset == self.preset, |button| {
                                button.bg(style::color(palette.colors.accent_tint))
                            })
                            .on_press(cx.listener(
                                move |this, _, window, cx| this.choose(preset, window, cx),
                            ))
                        },
                    )))
                })
                .when(!self.thunderbird.is_empty(), |this| {
                    this.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(style::text("From Thunderbird:", TextRole::ReadingMeta, cx))
                            .children(self.thunderbird.iter().enumerate().map(
                                |(index, account)| {
                                    let account = account.clone();
                                    div()
                                        .id(("thunderbird-account", index))
                                        .px_3()
                                        .py_2()
                                        .rounded(px(palette.radii.button))
                                        .border_1()
                                        .border_color(style::color(palette.colors.border_soft))
                                        .cursor_pointer()
                                        .child(style::text(
                                            account.address.clone(),
                                            TextRole::ButtonLabel,
                                            cx,
                                        ))
                                        .on_press(cx.listener(move |this, _, window, cx| {
                                            this.use_thunderbird(&account, window, cx)
                                        }))
                                },
                            )),
                    )
                })
                .child(style::text(self.preset.hint(), TextRole::ReadingMeta, cx));
        content = if let Some((_, address)) = &self.reconnect {
            content.child(style::text(address.clone(), TextRole::EventTitle, cx))
        } else {
            content.child(reach::field(&self.address).named("Email address"))
        };
        if self.preset == Preset::Microsoft {
            if snail_services::microsoft::MicrosoftOAuth::configured().is_none()
                || !read(&self.client_id, cx).is_empty()
            {
                content = content.child(style::text("Use the client ID from a Microsoft Entra desktop app registration with IMAP and SMTP permission.", TextRole::ReadingMeta, cx))
                    .child(reach::field(&self.client_id).named("Client ID"));
            }
        } else {
            content = content.child(reach::field(&self.password));
            if self.preset == Preset::Bridge {
                content = content.child(
                    button(
                        "bridge-cert",
                        if self.bridge_certificate.is_some() {
                            "Replace Bridge certificate"
                        } else {
                            "Choose Bridge certificate"
                        },
                        cx,
                    )
                    .on_press(cx.listener(|this, _, _, cx| this.choose_certificate(cx))),
                );
            }
            if self.preset == Preset::Other
                || self.expanded
                || self.reconnect.is_some()
                || self.preset == Preset::Bridge
            {
                content = content.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .when(
                            self.preset == Preset::Other && self.reconnect.is_none(),
                            |row| {
                                row.child(
                                    button("mail-discover-servers", "Find settings", cx).on_press(
                                        cx.listener(|this, _, window, cx| {
                                            this.discover(window, cx)
                                        }),
                                    ),
                                )
                            },
                        )
                        .child(
                            button(
                                "mail-manual-servers",
                                if self.expanded {
                                    "Hide server settings"
                                } else {
                                    "Edit server settings"
                                },
                                cx,
                            )
                            .on_press(cx.listener(|this, _, _, cx| {
                                if !this.busy {
                                    this.expanded = !this.expanded;
                                    cx.notify();
                                }
                            })),
                        ),
                );
            }
            if self.expanded {
                content = content.child(self.servers(cx));
            }
        }
        content = content
            .when_some(self.notice.clone(), |this, notice| {
                this.child(style::text(notice, TextRole::ReadingMeta, cx))
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    style::text(error, TextRole::ReadingMeta, cx)
                        .text_color(style::color(palette.colors.danger)),
                )
            })
            .when_some(self.untrusted.clone(), |this, untrusted| {
                this.child(certificate::question(
                    &untrusted,
                    cx.listener(|this, _, window, cx| {
                        if let Some(untrusted) = this.untrusted.take() {
                            pinned_tls::trust(&mut this.trusted, untrusted.certificate);
                            this.connect(window, cx);
                        }
                    }),
                    cx,
                ))
            });
        let connect = match (self.preset, self.reconnect.is_some()) {
            (Preset::Microsoft, _) => "Sign in with Microsoft",
            (_, true) => "Reconnect",
            _ => "Connect mail",
        };
        if self.busy {
            if self.cancel.is_some() {
                content = content.child(button("mail-cancel-sign-in", "Cancel", cx).on_press(
                    cx.listener(|this, _, _, _| {
                        if let Some(cancel) = &this.cancel {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }),
                ));
            }
        } else {
            content = content.child(
                button("mail-connect-account", connect, cx)
                    .bg(style::color(palette.colors.accent_tint))
                    .on_press(cx.listener(|this, _, window, cx| this.connect(window, cx))),
            );
        }
        content
    }
}

fn field(
    placeholder: &'static str,
    value: &str,
    masked: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    cx.new(|cx| {
        let mut state = InputState::new(window, cx)
            .placeholder(tr(placeholder))
            .masked(masked);
        if !value.is_empty() {
            state.set_value(value.to_string(), window, cx);
        }
        state
    })
}

fn read(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().to_string()
}
fn fill(input: &Entity<InputState>, value: String, window: &mut Window, cx: &mut App) {
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

fn button(id: impl Into<ElementId>, label: &'static str, cx: &App) -> Stateful<Div> {
    let palette = style::palette(cx);
    div()
        .id(id)
        .self_start()
        .px_3()
        .py_2()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_soft))
        .cursor_pointer()
        .child(style::text(label, TextRole::ButtonLabel, cx))
}
