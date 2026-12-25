//! S/MIME certificates for the current session. Private keys are never saved by Snail.
use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::Press as _;
use crate::style::px;
use gpui_kit::{
    component::{Root, TitleBar, input::InputState},
    prelude::*,
    *,
};
use snail_ui::text::TextRole;
use snail_ui::words::tr;
use snail_ui::{tr, words};

use crate::{mail_model::MailModel, message_actions::button, style};

pub fn open(mail: MailModel, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(640.), px(475.)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(460.), px(380.))),
            window_decorations: Some(WindowDecorations::Client),
            app_id: Some(snail_core::paths::APP_ID.into()),
            ..TitleBar::window_options()
        },
        move |window, cx| {
            window.set_window_title(tr("S/MIME certificates"));
            let view = cx.new(|cx| {
                let password = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(tr("PKCS#12 password, if set"))
                        .masked(true)
                });
                Manager {
                    certificates: mail.smime_certificates(),
                    mail,
                    password,
                    busy: false,
                    status: None,
                }
            });
            cx.new(|cx| Root::new(view, window, cx))
        },
    )
    .ok();
}

struct Manager {
    mail: MailModel,
    password: Entity<InputState>,
    certificates: Vec<snail_services::smime::Certificate>,
    busy: bool,
    status: Option<String>,
}

impl Manager {
    fn import(&mut self, identity: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let dialog = if identity {
            rfd::FileDialog::new().add_filter(tr("PKCS#12 identity"), &["p12", "pfx"])
        } else {
            rfd::FileDialog::new()
                .add_filter(tr("X.509 certificate"), &["pem", "cer", "crt", "der"])
        };
        let Some(path) = dialog.pick_file() else {
            return;
        };
        let password = identity.then(|| {
            let value = self.password.read(cx).value().to_string();
            self.password
                .update(cx, |input, cx| input.set_value("", window, cx));
            value
        });
        let mail = self.mail.clone();
        self.busy = true;
        self.status = Some(tr("Importing certificate…").into());
        cx.notify();
        let work = cx
            .background_executor()
            .spawn_guarded(async move { mail.import_smime(&path, password) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.status = Some(match result {
                    Ok(cert) => tr!(
                        "Imported {addresses} for this session.",
                        addresses = cert.addresses.join(", ")
                    ),
                    Err(error) => tr!(
                        "Could not import the certificate. {error}",
                        error = words::error_text(&error)
                    ),
                });
                this.certificates = this.mail.smime_certificates();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for Manager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = style::palette(cx);
        div().size_full().flex().flex_col().gap_3().p_5()
            .bg(style::color(palette.colors.canvas)).text_color(style::color(palette.colors.ink))
            .child(style::text("S/MIME certificates",TextRole::ListHeaderTitle,cx))
            .child(style::text("An identity is your certificate and private key for signing and decryption. A recipient certificate lets you encrypt to that address. Verify its fingerprint with the recipient before importing it.",TextRole::ReadingMeta,cx))
            .child(style::text("Imports last until Snail quits. Private keys and decrypted bodies aren’t saved by Snail.",TextRole::ReadingMeta,cx))
            .child(div().flex().flex_wrap().items_center().gap_2()
                .child(div().min_w(px(195.)).flex_1().child(reach::field(&self.password)))
                .child(button("smime-import-identity","Import identity…",cx)
                    .on_press(cx.listener(|this,_,window,cx|this.import(true,window,cx))))
                .child(button("smime-import-recipient","Import recipient…",cx)
                    .on_press(cx.listener(|this,_,window,cx|this.import(false,window,cx)))))
            .child(div().id("smime-imported-list").min_h_0().flex_1().overflow_y_scroll()
                .when(self.certificates.is_empty(),|this|this.child(style::text("No certificates are loaded.",TextRole::ReadingMeta,cx)))
                .children(self.certificates.iter().map(|cert|div().py_2()
                    .border_b_1().border_color(style::color(palette.colors.border_soft))
                    .child(style::text(format!("{} · {}",if cert.identity {"Identity"} else {"Recipient"},cert.addresses.join(", ")),TextRole::SidebarItem,cx))
                    .child(style::text(format!("SHA-256 {}",cert.fingerprint),TextRole::ReadingMeta,cx)))))
            .when_some(self.status.clone(),|this,status|this.child(style::text(status,TextRole::ReadingMeta,cx)))
            .child(div().flex().justify_end().gap_2()
                .when(!self.certificates.is_empty() && !self.busy,|this|this.child(button("smime-clear","Clear session certificates",cx)
                    .on_press(cx.listener(|this,_,_,cx| {
                        this.mail.clear_smime();
                        this.certificates.clear();
                        this.status=Some(tr("Cleared the session certificates.").into());
                        cx.notify();
                    }))))
                .child(button("smime-close","Done",cx).on_press(|_,window,_|window.remove_window())))
    }
}
