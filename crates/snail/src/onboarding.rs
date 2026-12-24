//! First run: connect Google or iCloud (plan.md E3.1/E3.4, E14.3). Shown in place of the mailbox
//! until an account exists, and again when the user reconnects one.
//!
//! Two steps, because Google requires both. First the **OAuth client** — a personal Snail uses
//! the owner's own Google Cloud "Desktop app" client, chosen as the JSON file the console
//! downloads (or pasted as ID and secret). Then **sign-in**, in the system browser over the
//! loopback redirect. Snail keeps the client and the resulting refresh token in the OS keychain
//! and never sees the Google password.

use crate::style::px;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_services::auth::GoogleOAuth;
use snail_ui::text::TextRole;

use crate::style;
use crate::sync_model::{SetupCollectionKind, SyncHub};

const CONSOLE_URL: &str = "https://console.cloud.google.com/apis/credentials";
const GMAIL_API_URL: &str = "https://console.cloud.google.com/apis/library/gmail.googleapis.com";
const APPLE_ACCOUNT_URL: &str = "https://account.apple.com/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Reading the keychain for a saved client.
    Loading,
    /// Choose the account provider before asking for provider-specific credentials.
    Provider,
    /// No client yet: choose or paste one.
    Client,
    /// Ready to sign in.
    SignIn,
    /// The browser is open; waiting for Google to redirect back.
    Waiting,
    /// Enter the iCloud address and app-specific password.
    ICloud,
    /// CalDAV and IMAP discovery are running off the UI thread.
    ICloudWaiting,
    Mail,
    /// OAuth and discovery succeeded; no message or event has been pulled yet.
    Choose,
}

/// "Use Snail without an account": the shell opens Calendar on this computer (C1.2).
pub struct UseWithoutAccount;

impl EventEmitter<UseWithoutAccount> for Onboarding {}

pub struct Onboarding {
    hub: Entity<SyncHub>,
    step: Step,
    client: Option<GoogleOAuth>,
    /// Show the paste fields instead of the file button.
    paste: bool,
    client_id: Entity<InputState>,
    client_secret: Entity<InputState>,
    icloud_address: Entity<InputState>,
    icloud_password: Entity<InputState>,
    icloud_username: Entity<InputState>,
    mail_form: Option<Entity<crate::account_form::AccountForm>>,
    mail_subscription: Option<Subscription>,
    error: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
    /// Bumped per sign-in attempt, so a superseded attempt's late result is ignored.
    attempt: u64,
    connected_address: Option<String>,
}

impl Onboarding {
    pub fn new(hub: Entity<SyncHub>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let client_id = cx.new(|cx| {
            InputState::new(window, cx).placeholder("1234-abc.apps.googleusercontent.com")
        });
        let client_secret = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Client secret")
                .masked(true)
        });
        let icloud_address =
            cx.new(|cx| InputState::new(window, cx).placeholder("name@icloud.com"));
        let icloud_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("xxxx-xxxx-xxxx-xxxx")
                .masked(true)
        });
        let icloud_username = cx
            .new(|cx| InputState::new(window, cx).placeholder("IMAP username (optional override)"));
        let load = hub.update(cx, |hub, cx| hub.load_client(cx));
        cx.spawn(async move |this, cx| {
            let client = load.await;
            this.update(cx, |this, cx| {
                this.client = client;
                this.step = Step::Provider;
                cx.notify();
            })
            .ok();
        })
        .detach();
        Self {
            hub,
            step: Step::Loading,
            client: None,
            paste: false,
            client_id,
            client_secret,
            icloud_address,
            icloud_password,
            icloud_username,
            mail_form: None,
            mail_subscription: None,
            error: None,
            cancel: None,
            attempt: 0,
            connected_address: None,
        }
    }

    fn choose_google(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.step = if self.client.is_some() {
            Step::SignIn
        } else {
            Step::Client
        };
        cx.notify();
    }

    fn choose_icloud(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.step = Step::ICloud;
        cx.notify();
    }

    fn choose_mail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        let form = cx.new(|cx| crate::account_form::AccountForm::new(hub, true, None, window, cx));
        self.mail_subscription = Some(cx.subscribe(
            &form,
            |this, _, event: &crate::account_form::MailConnected, cx| {
                this.connected_address = Some(event.0.address.clone());
                this.step = Step::Choose;
                this.mail_form = None;
                this.mail_subscription = None;
                cx.notify();
            },
        ));
        self.mail_form = Some(form);
        self.error = None;
        self.step = Step::Mail;
        cx.notify();
    }

    /// Gmail over IMAP, without a Google Cloud client.
    fn choose_gmail_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_mail(window, cx);
        if let Some(form) = &self.mail_form {
            form.update(cx, |form, cx| {
                form.choose(snail_services::imap_account::Preset::Gmail, window, cx)
            });
        }
    }

    fn app_password_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().child(
            secondary_button("Use an app password instead", cx).on_click(
                cx.listener(|this, _, window, cx| this.choose_gmail_password(window, cx)),
            ),
        )
    }

    fn show_provider(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.attempt += 1;
        self.error = None;
        self.step = Step::Provider;
        self.mail_form = None;
        self.mail_subscription = None;
        cx.notify();
    }

    /// "Choose client JSON…": the file Google Cloud Console's "Download JSON" gives you.
    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Choose your Google OAuth client JSON")
            .add_filter("JSON", &["json"])
            .pick_file()
        else {
            return;
        };
        let parsed = std::fs::read_to_string(&path)
            .map_err(|error| format!("Could not read {}: {error}", path.display()))
            .and_then(|json| {
                GoogleOAuth::from_client_json(&json).map_err(|error| error.to_string())
            });
        self.use_client(parsed, cx);
    }

    fn save_pasted(&mut self, cx: &mut Context<Self>) {
        let id = self.client_id.read(cx).value().to_string();
        let secret = self.client_secret.read(cx).value().to_string();
        let parsed = GoogleOAuth::checked(&id, &secret).map_err(|error| error.to_string());
        self.use_client(parsed, cx);
    }

    fn use_client(&mut self, parsed: Result<GoogleOAuth, String>, cx: &mut Context<Self>) {
        let client = match parsed {
            Ok(client) => client,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.error = None;
        let save = self
            .hub
            .update(cx, |hub, cx| hub.save_client(client.clone(), cx));
        cx.spawn(async move |this, cx| {
            let saved = save.await;
            this.update(cx, |this, cx| {
                match saved {
                    Ok(()) => {
                        this.client = Some(client);
                        this.step = Step::SignIn;
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            self.step = Step::Client;
            cx.notify();
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.error = None;
        self.step = Step::Waiting;
        self.attempt += 1;
        let attempt = self.attempt;
        let connect = self
            .hub
            .update(cx, |hub, cx| hub.connect(client, cancel, cx));
        cx.spawn(async move |this, cx| {
            let result = connect.await;
            this.update(cx, |this, cx| {
                if this.attempt != attempt {
                    return;
                }
                this.cancel = None;
                match result {
                    Ok(address) => {
                        this.connected_address = Some(address);
                        this.step = Step::Choose;
                    }
                    Err(error) => {
                        // A cancel is the user's own choice; say nothing.
                        this.error = (error != "Sign-in was cancelled.").then_some(error);
                        this.step = Step::SignIn;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The tab was closed or lost: abandon the waiting listener and start a fresh sign-in.
    fn restart_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.sign_in(cx);
    }

    fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    fn connect_icloud(&mut self, cx: &mut Context<Self>) {
        let address = self.icloud_address.read(cx).value().to_string();
        let password = self.icloud_password.read(cx).value().to_string();
        let username = self.icloud_username.read(cx).value().to_string();
        self.error = None;
        self.step = Step::ICloudWaiting;
        self.attempt += 1;
        let attempt = self.attempt;
        let connect = self.hub.update(cx, |hub, cx| {
            hub.connect_icloud(address, password, username, cx)
        });
        cx.spawn(async move |this, cx| {
            let result = connect.await;
            this.update(cx, |this, cx| {
                if this.attempt != attempt {
                    return;
                }
                match result {
                    Ok(address) => {
                        this.connected_address = Some(address);
                        this.step = Step::Choose;
                    }
                    Err(error) => {
                        this.error = Some(error);
                        this.step = Step::ICloud;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn change_client(&mut self, cx: &mut Context<Self>) {
        self.step = Step::Client;
        self.error = None;
        cx.notify();
    }

    fn back_to_mail(&mut self, cx: &mut Context<Self>) {
        self.cancel_sign_in(cx);
        self.hub.update(cx, |hub, cx| hub.cancel_reconnect(cx));
    }

    fn finish_setup(&mut self, cx: &mut Context<Self>) {
        crate::settings::dismiss_default_mail_offer(cx);
        self.hub.update(cx, |hub, cx| hub.finish_setup(cx));
    }
}

fn open_url(url: &str) {
    if let Err(error) = snail_services::auth::open_in_browser(url) {
        log::warn!("could not open {url}: {error:#}");
    }
}

/// Where the secrets end up, in the words each platform uses.
fn keychain_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "the macOS Keychain"
    } else if cfg!(target_os = "windows") {
        "Windows Credential Manager"
    } else {
        "your Secret Service keyring"
    }
}

fn primary_button(label: &'static str, cx: &App) -> Stateful<Div> {
    let palette = style::palette(cx);
    div()
        .id(label)
        .px_4()
        .py(px(7.0))
        .rounded(px(palette.radii.button))
        .bg(style::color(palette.colors.accent_fill))
        .text_color(style::color(palette.colors.on_accent))
        .cursor_pointer()
        .hover(|this| this.opacity(0.92))
        .child(style::text(label, TextRole::ButtonLabelFilled, cx))
}

fn secondary_button(label: &'static str, cx: &App) -> Stateful<Div> {
    let palette = style::palette(cx);
    div()
        .id(label)
        .px_4()
        .py(px(7.0))
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_strong))
        .text_color(style::color(palette.colors.secondary))
        .cursor_pointer()
        .hover(|this| this.bg(style::color(palette.colors.sunken)))
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

fn link(label: &'static str, url: &'static str, cx: &App) -> Stateful<Div> {
    let palette = style::palette(cx);
    div()
        .id(label)
        .cursor_pointer()
        .text_color(style::color(palette.colors.accent))
        .text_size(px(12.5))
        .child(label)
        .on_click(move |_, _, _| open_url(url))
}

/// One numbered instruction.
fn instruction(number: usize, body: AnyElement, cx: &App) -> Div {
    let palette = style::palette(cx);
    div()
        .flex()
        .gap_3()
        .items_start()
        .child(
            div()
                .flex_none()
                .size(px(20.0))
                .rounded_full()
                .bg(style::color(palette.colors.accent_tint))
                .flex()
                .items_center()
                .justify_center()
                .child(style::text(number.to_string(), TextRole::SidebarCount, cx)),
        )
        .child(div().flex_1().min_w_0().pt(px(1.0)).child(body))
}

impl Render for Onboarding {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        let reconnecting = self.hub.read(cx).has_accounts();

        let (label, title, body): (&str, &str, String) = match self.step {
            Step::Loading => ("Accounts", "Connect an account", "Checking the keychain…".into()),
            Step::Provider => (
                "First run",
                "Connect an account",
                "Choose your mail provider. Snail keeps credentials in the operating system’s secure store."
                    .into(),
            ),
            Step::Client => (
                "Step 1 of 3",
                "Connect your Google Cloud client",
                "Snail talks to Gmail through your own OAuth client, so nothing sits between you \
                 and Google. It takes a few minutes, once."
                    .into(),
            ),
            Step::SignIn => (
                "Step 2 of 3",
                if reconnecting {
                    "Sign in to Gmail again"
                } else {
                    "Sign in with Google"
                },
                format!(
                    "Your browser opens Google's sign-in page. Snail never sees your password — it \
                     keeps only a refresh token, in {}. Google will warn that the app is not \
                     verified: it is your own client, so choose Advanced, then continue.",
                    keychain_name()
                ),
            ),
            Step::Waiting => (
                "Step 2 of 3",
                "Waiting for Google…",
                "Finish signing in in your browser, then come back here. Snail will discover \
                 your mailboxes and calendars before downloading their contents."
                    .into(),
            ),
            Step::ICloud => (
                "iCloud",
                if reconnecting {
                    "Connect iCloud again"
                } else {
                    "Connect iCloud"
                },
                format!(
                    "Use an app-specific password, not your Apple Account password. Snail stores it in {} and verifies both Calendar and Mail before saving the account.",
                    keychain_name()
                ),
            ),
            Step::ICloudWaiting => (
                "iCloud",
                "Checking your iCloud account…",
                "Snail is discovering the CalDAV account, IMAP login, mailboxes, and service endpoints. Nothing is downloaded until you choose what to sync."
                    .into(),
            ),
            Step::Mail => (
                "Mail",
                "Connect a mail account",
                "Choose your provider or look up the server settings for any IMAP mailbox.".into(),
            ),
            Step::Choose => (
                "Step 3 of 3",
                "Choose what to sync",
                format!(
                    "{} is connected. Turn off anything you do not want stored locally, then \
                     start the first sync.",
                    self.connected_address
                        .as_deref()
                        .unwrap_or("Your account")
                ),
            ),
        };

        let mut content = div().flex().flex_col().gap_4();
        match self.step {
            Step::Loading => {}
            Step::Provider => {
                content = content
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_4()
                            .rounded(px(palette.radii.card))
                            .border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .child(style::text("Google", TextRole::EventTitle, cx))
                            .child(style::text(
                                "Gmail and Google Calendar through your personal OAuth client.",
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .child(primary_button("Continue with Google", cx).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.choose_google(cx)),
                            ))
                            .child(self.app_password_button(cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_4()
                            .rounded(px(palette.radii.card))
                            .border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .child(style::text("iCloud", TextRole::EventTitle, cx))
                            .child(style::text(
                                "iCloud Mail and Calendar with an Apple app-specific password.",
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .child(primary_button("Continue with iCloud", cx).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.choose_icloud(cx)),
                            )),
                    )
                    .child(
                        div()
                            .flex().flex_col().gap_2().p_4()
                            .rounded(px(palette.radii.card)).border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .child(style::text("More mail providers", TextRole::EventTitle, cx))
                            .child(style::text("Microsoft, Fastmail, Yahoo, Proton Bridge, or another IMAP account.", TextRole::ReadingMeta, cx))
                            .child(primary_button("Connect another mail provider", cx)
                                .on_click(cx.listener(|this, _, window, cx| this.choose_mail(window, cx)))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_4()
                            .rounded(px(palette.radii.card))
                            .border_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .child(style::text("No account", TextRole::EventTitle, cx))
                            .child(style::text(
                                "Calendar and reminders kept on this computer. Subscribe to \
                                 holidays or import a calendar file; connect mail any time.",
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .child(
                                secondary_button("Use Calendar on this computer", cx)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| cx.emit(UseWithoutAccount)),
                                    ),
                            ),
                    );
            }
            Step::Client => {
                let steps = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(instruction(
                        1,
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(style::text(
                                "In Google Cloud Console, pick or create a project and enable the \
                                 Gmail API.",
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .child(link("Enable the Gmail API ↗", GMAIL_API_URL, cx))
                            .into_any_element(),
                        cx,
                    ))
                    .child(instruction(
                        2,
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(style::text(
                                "Under Credentials, create an OAuth client ID of type \"Desktop \
                                 app\". On the consent screen choose External, then Publish the \
                                 app — left in Testing, Google signs you out every 7 days.",
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .child(link("Open Credentials ↗", CONSOLE_URL, cx))
                            .into_any_element(),
                        cx,
                    ))
                    .child(instruction(
                        3,
                        style::text(
                            "Download the client's JSON and choose it below.",
                            TextRole::ReadingMeta,
                            cx,
                        )
                        .into_any_element(),
                        cx,
                    ));
                content = content.child(steps);
                if self.paste {
                    content = content.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(style::text("Client ID", TextRole::ComposeLabel, cx))
                            .child(Input::new(&self.client_id))
                            .child(style::text("Client secret", TextRole::ComposeLabel, cx))
                            .child(Input::new(&self.client_secret))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .pt_1()
                                    .child(primary_button("Save client", cx).on_click(
                                        cx.listener(|this, _, _, cx| this.save_pasted(cx)),
                                    ))
                                    .child(secondary_button("Choose JSON instead", cx).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.paste = false;
                                            cx.notify();
                                        }),
                                    )),
                            ),
                    );
                } else {
                    content = content.child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                primary_button("Choose client JSON…", cx)
                                    .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
                            )
                            .child(secondary_button("Paste ID and secret", cx).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.paste = true;
                                    this.error = None;
                                    cx.notify();
                                }),
                            )),
                    );
                }
                content = content.child(self.app_password_button(cx));
            }
            Step::SignIn => {
                let client_id = self
                    .client
                    .as_ref()
                    .map(|client| client.client_id.clone())
                    .unwrap_or_default();
                content = content
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                primary_button("Sign in with Google", cx)
                                    .on_click(cx.listener(|this, _, _, cx| this.sign_in(cx))),
                            )
                            .child(
                                secondary_button("Use a different client", cx)
                                    .on_click(cx.listener(|this, _, _, cx| this.change_client(cx))),
                            ),
                    )
                    .child(self.app_password_button(cx))
                    .child(
                        div().min_w_0().child(
                            style::text(format!("Client {client_id}"), TextRole::SidebarCount, cx)
                                .truncate(),
                        ),
                    );
            }
            Step::Waiting => {
                content = content.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            primary_button("Open the browser again", cx)
                                .on_click(cx.listener(|this, _, _, cx| this.restart_sign_in(cx))),
                        )
                        .child(
                            secondary_button("Cancel", cx)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_sign_in(cx))),
                        ),
                );
            }
            Step::ICloud => {
                content = content
                    .child(instruction(
                        1,
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(style::text(
                                "At account.apple.com, open Sign-In and Security → App-Specific Passwords, then create one for Snail.",
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .child(link("Open Apple Account ↗", APPLE_ACCOUNT_URL, cx))
                            .into_any_element(),
                        cx,
                    ))
                    .child(instruction(
                        2,
                        style::text(
                            "Two-factor authentication is required. Apple permits 25 active app passwords, and changing your Apple Account password revokes all of them.",
                            TextRole::ReadingMeta,
                            cx,
                        )
                        .into_any_element(),
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(style::text("iCloud email", TextRole::ComposeLabel, cx))
                            .child(Input::new(&self.icloud_address))
                            .child(style::text(
                                "App-specific password",
                                TextRole::ComposeLabel,
                                cx,
                            ))
                            .child(Input::new(&self.icloud_password))
                            .child(style::text(
                                "IMAP username override (optional)",
                                TextRole::ComposeLabel,
                                cx,
                            ))
                            .child(Input::new(&self.icloud_username))
                            .child(style::text(
                                "Usually Snail tries the full address, then its name part. Legacy @me.com, @mac.com, and custom-domain accounts can override the IMAP username.",
                                TextRole::SidebarCount,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                primary_button("Connect iCloud", cx).on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.connect_icloud(cx)),
                                ),
                            )
                            .child(
                                secondary_button("Back", cx).on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.show_provider(cx)),
                                ),
                            ),
                    );
            }
            Step::ICloudWaiting => {
                content = content.child(secondary_button("Back", cx).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.show_provider(cx)),
                ));
            }
            Step::Mail => {
                if let Some(form) = &self.mail_form {
                    content = content.child(form.clone());
                }
                content = content.child(
                    secondary_button("Choose another provider", cx)
                        .on_click(cx.listener(|this, _, _, cx| this.show_provider(cx))),
                );
            }
            Step::Choose => {
                let collections = self.hub.read(cx).setup_collections();
                let mut choices = div()
                    .rounded(px(palette.radii.card))
                    .border_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .overflow_hidden();
                for collection in collections {
                    let item = collection.clone();
                    let hub = self.hub.clone();
                    choices = choices.child(
                        div()
                            .id((
                                "setup-collection",
                                ((collection.kind as u64) << 32) | collection.id as u64,
                            ))
                            .h(px(42.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .border_b_1()
                            .border_color(style::color(palette.colors.border_soft))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                hub.update(cx, |hub, cx| {
                                    hub.set_setup_collection(&item, !item.enabled, cx)
                                });
                            })
                            .child(style::text(
                                match collection.kind {
                                    SetupCollectionKind::Mailbox => "MAIL",
                                    SetupCollectionKind::Calendar => "CALENDAR",
                                },
                                TextRole::SectionLabel,
                                cx,
                            ))
                            .child(div().w(px(16.0)))
                            .child(style::text(collection.name, TextRole::EventTitle, cx))
                            .child(div().flex_1())
                            .child(if collection.enabled { "On" } else { "Off" }),
                    );
                }
                if crate::settings::default_mail_offer(cx) {
                    choices = choices.child(
                        div()
                            .p_3()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(style::text(
                                "Use Snail for email links",
                                TextRole::ListHeaderTitle,
                                cx,
                            ))
                            .child(style::text(
                                crate::system_open::default_mail_help(),
                                TextRole::ReadingMeta,
                                cx,
                            ))
                            .when(crate::system_open::can_request_default(), |view| {
                                view.child(
                                    secondary_button("Make Snail the default mail app", cx)
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            crate::settings::dismiss_default_mail_offer(cx);
                                            crate::system_open::request_default(cx);
                                            cx.notify();
                                        })),
                                )
                            }),
                    );
                }
                content = content.child(choices).child(
                    primary_button("Start syncing", cx)
                        .on_click(cx.listener(|this, _, _, cx| this.finish_setup(cx))),
                );
            }
        }

        if matches!(self.step, Step::Client | Step::SignIn) {
            content = content.child(
                secondary_button("Choose another provider", cx).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.show_provider(cx)),
                ),
            );
        }

        let error = self.error.clone().map(|error| {
            div()
                .px_3()
                .py_2()
                .rounded(px(palette.radii.button))
                .bg(style::color(palette.colors.sunken))
                .border_1()
                .border_color(style::color(palette.colors.border_strong))
                .child(style::text(error, TextRole::ReadingMeta, cx))
        });

        let card = div()
            .w(px(520.0))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_4()
            .p(px(28.0))
            .rounded(px(palette.radii.card))
            .border_1()
            .border_color(style::color(palette.colors.border))
            .bg(style::color(palette.colors.card))
            .child(style::text(
                label.to_uppercase(),
                TextRole::SectionLabel,
                cx,
            ))
            .child(style::text(title, TextRole::ReadingSubject, cx))
            .child(style::text(body, TextRole::ReadingMeta, cx))
            .when_some(error, |this, error| this.child(error))
            .child(content);

        div()
            .id("onboarding")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .p_6()
            .bg(style::color(palette.colors.canvas))
            .child(card)
            .when(reconnecting, |this| {
                this.child(
                    div()
                        .id("back-to-mail")
                        .cursor_pointer()
                        .child(style::text("Back to mail", TextRole::ButtonLabel, cx))
                        .on_click(cx.listener(|this, _, _, cx| this.back_to_mail(cx))),
                )
            })
    }
}
