//! The compose window (plan.md E7.1–E7.10): recipient tokens (7.2), contacts autocomplete (7.3),
//! attachments (7.7), a minimal rich-text mode (7.8), draft autosave (7.6) and undo send (7.10).

use crate::crash::SpawnGuarded as _;
use crate::reach;
use crate::reach::{Press as _, spoken};
use crate::style::px;
use snail_ui::words::tr;
use snail_ui::{tr, words};
use std::{
    cell::RefCell,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{Root, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::*;

use snail_core::compose::{self, Attachment, Draft, InlineImage};
use snail_core::mime::Recipient;
use snail_core::store::ContactRow;
use snail_ui::text::TextRole;

use crate::commands::RunCommand;
use crate::mail_model::{DraftEncryption, FromAddress, MailModel};
use crate::style;
use snail_ui::commands::CommandId;

mod spelling;
mod templates;
use spelling::{SpellEdit, Spelling};

const AUTOSAVE: Duration = Duration::from_millis(1000);
const MAX_SUGGESTIONS: u32 = 5;

pub fn open(mail: MailModel, mut draft: Draft, cx: &mut App) {
    if draft.from_addr.is_none() {
        draft.from_addr = mail.default_from();
    }
    mail.complete_sender(&mut draft);
    if let Some(signature) = signature_for(&mail, draft.from_addr.as_deref(), cx) {
        let marker = format!("-- \n{}", signature.trim());
        if !draft.body_text.contains(&marker) {
            draft.body_text = compose::with_signature(&draft.body_text, &signature);
        }
    }
    open_window(mail, draft, None, cx);
}

fn signature_for(mail: &MailModel, address: Option<&str>, cx: &App) -> Option<String> {
    mail.signature_for(address)
        .or_else(|| crate::settings::signature_for(address, cx))
}

pub fn resume(
    mail: MailModel,
    draft: Draft,
    id: i64,
    hash: String,
    private: Option<DraftEncryption>,
    cx: &mut App,
) {
    open_window(mail, draft, Some((id, hash, private)), cx);
}

fn open_window(
    mail: MailModel,
    mut draft: Draft,
    existing: Option<(i64, String, Option<DraftEncryption>)>,
    cx: &mut App,
) {
    draft
        .message_id
        .get_or_insert_with(|| format!("{:032x}@draft.snail", rand::random::<u128>()));
    let bounds = Bounds::centered(None, size(px(660.0), px(560.0)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(520.0), px(420.0))),
            window_decorations: Some(WindowDecorations::Client),
            // Wayland matches the window to `dev.snail.app.desktop` for its icon.
            app_id: Some(snail_core::paths::APP_ID.into()),
            ..TitleBar::window_options()
        },
        move |window, cx| {
            window.set_window_title(&window_title(draft.subject.as_str()));
            let view = cx.new(|cx| Compose::new(mail, draft, existing, window, cx));
            let compose = view.downgrade();
            window.on_window_should_close(cx, move |_, cx| {
                compose
                    .update(cx, |this, cx| this.prepare_close(cx))
                    .unwrap_or(true)
            });
            cx.new(|cx| Root::new(view, window, cx))
        },
    )
    .ok();
}

fn window_title(subject: &str) -> String {
    let subject = subject.trim();
    if subject.is_empty() {
        tr("New message").into()
    } else {
        subject.replace(['\r', '\n'], " ")
    }
}

struct Compose {
    mail: MailModel,
    draft: Draft,
    /// The From choices, while they are showing.
    from_choices: Option<Vec<FromAddress>>,
    to_tokens: Vec<Recipient>,
    cc_tokens: Vec<Recipient>,
    to_input: Entity<InputState>,
    cc_input: Entity<InputState>,
    bcc_input: Entity<InputState>,
    show_bcc: bool,
    subject: Entity<InputState>,
    body: Entity<TextareaState>,
    suggestions: Vec<ContactRow>,
    suggestions_generation: u64,
    /// The templates panel, while it is open.
    templates: Option<Vec<crate::mail_model::Template>>,
    template_note: Option<String>,
    attachments: Vec<Attachment>,
    rich: bool,
    focus: FocusHandle,
    _focus_lost: Subscription,
    draft_id: Option<i64>,
    saved_hash: Option<String>,
    dirty: bool,
    save_failed: bool,
    last_edit: Option<Instant>,
    saved_at: Option<Instant>,
    send_at: Option<Instant>,
    delivery_at: Option<i64>,
    schedule: Entity<InputState>,
    showing_schedule: bool,
    send_without_attachment: Option<Option<i64>>,
    spelling: Spelling,
    spell_generation: u64,
    spell_geometry: Rc<RefCell<SpellGeometry>>,
    loading_files: usize,
    pgp_sign: bool,
    pgp_encrypt: bool,
    smime_sign: bool,
    smime_encrypt: bool,
    pgp_error: Option<String>,
    pgp_missing: Vec<String>,
    pgp_preflight_pending: bool,
    pgp_preflight_generation: u64,
    preparing_pgp: bool,
    prepared_raw: Option<Vec<u8>>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct SpellGeometry {
    words: Vec<(Range<usize>, Bounds<Pixels>)>,
    selected: bool,
}

impl Compose {
    fn new(
        mail: MailModel,
        draft: Draft,
        existing: Option<(i64, String, Option<DraftEncryption>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (id, saved_hash, was_private) = existing
            .map_or((None, None, None), |(id, hash, private)| {
                (Some(id), Some(hash), private)
            });
        let to_input = cx.new(|cx| InputState::new(window, cx).placeholder(tr("To")));
        let cc_input = cx.new(|cx| InputState::new(window, cx).placeholder(tr("Cc")));
        let bcc_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Bcc"))
                .default_value(
                    draft
                        .bcc
                        .iter()
                        .map(|recipient| recipient.address.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                )
        });
        let subject = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr("Subject"))
                .default_value(draft.subject.clone())
        });
        let body = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr("Write your message…"))
                .default_value(
                    draft
                        .body_html
                        .clone()
                        .unwrap_or_else(|| draft.body_text.clone()),
                )
        });
        let schedule = cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD HH:MM"));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &to_input,
            window,
            |this, _state, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_recipient_change(true, window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &cc_input,
            window,
            |this, _state, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_recipient_change(false, window, cx);
                }
            },
        ));
        subscriptions.push(
            cx.subscribe_in(&subject, window, |this, state, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    window.set_window_title(&window_title(&state.read(cx).value()));
                    this.mark_dirty(cx);
                }
            }),
        );
        subscriptions.push(cx.subscribe(&bcc_input, |this, _state, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.mark_dirty(cx);
                this.refresh_pgp_preflight(cx);
            }
        }));
        subscriptions.push(cx.subscribe(&body, |this, _state, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.send_without_attachment = None;
                this.mark_dirty(cx);
                this.check_spelling_soon(cx);
            }
        }));

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Start where the typing does: a new message needs someone to go to.
        if draft.to.is_empty() {
            to_input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            body.update(cx, |body, cx| body.focus(window, cx));
        }
        let restore_focus = focus.clone();
        let focus_lost = cx.on_focus_lost(window, move |_this, window, cx| {
            if window.is_window_active() {
                window.focus(&restore_focus, cx);
            }
        });
        let rich = draft.body_html.is_some();
        let to_tokens = draft.to.clone();
        let cc_tokens = draft.cc.clone();
        let attachments = draft.attachments.clone();
        let show_bcc = !draft.bcc.is_empty();
        let pgp = crate::settings::pgp(cx);
        let mut this = Self {
            mail,
            draft,
            from_choices: None,
            to_tokens,
            cc_tokens,
            to_input,
            cc_input,
            bcc_input,
            show_bcc,
            subject,
            body,
            suggestions: Vec::new(),
            suggestions_generation: 0,
            templates: None,
            template_note: None,
            attachments,
            rich,
            focus,
            _focus_lost: focus_lost,
            draft_id: id,
            saved_hash,
            dirty: false,
            save_failed: false,
            last_edit: None,
            saved_at: None,
            send_at: None,
            delivery_at: None,
            schedule,
            showing_schedule: false,
            send_without_attachment: None,
            spelling: Spelling::new(),
            spell_generation: 0,
            spell_geometry: Rc::default(),
            loading_files: 0,
            pgp_sign: pgp.sign_by_default && was_private != Some(DraftEncryption::Smime),
            pgp_encrypt: was_private == Some(DraftEncryption::OpenPgp)
                || (was_private.is_none() && pgp.encrypt_by_default),
            smime_sign: false,
            smime_encrypt: was_private == Some(DraftEncryption::Smime),
            pgp_error: None,
            pgp_missing: Vec::new(),
            pgp_preflight_pending: false,
            pgp_preflight_generation: 0,
            preparing_pgp: false,
            prepared_raw: None,
            _subscriptions: subscriptions,
        };
        if this.pgp_encrypt {
            this.refresh_pgp_preflight(cx);
        }
        this.check_spelling_soon(cx);
        this
    }

    fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.last_edit = Some(Instant::now());
        cx.notify();
    }

    fn toggle_from_choices(&mut self, cx: &mut Context<Self>) {
        self.from_choices = match self.from_choices {
            Some(_) => None,
            None => Some(self.mail.from_addresses()),
        };
        cx.notify();
    }

    /// Send from another address: its name, reply-to and signature come with it, and so does the
    /// draft when another account sends it.
    fn choose_from(&mut self, choice: FromAddress, window: &mut Window, cx: &mut Context<Self>) {
        self.from_choices = None;
        if self.preparing_pgp || self.send_at.is_some() {
            return;
        }
        let old = self.draft.from_addr.clone();
        if old
            .as_deref()
            .is_some_and(|old| old.eq_ignore_ascii_case(&choice.address))
        {
            cx.notify();
            return;
        }
        let same_account = self.mail.sender_account(old.as_deref()) == Some(choice.account);
        if !self.rich {
            let body = self.body.read(cx).value().to_string();
            let swapped = compose::swap_signature(
                &body,
                signature_for(&self.mail, old.as_deref(), cx).as_deref(),
                signature_for(&self.mail, Some(&choice.address), cx).as_deref(),
            );
            if swapped != body {
                self.body
                    .update(cx, |state, cx| state.set_value(swapped, window, cx));
            }
        }
        self.draft.from_addr = Some(choice.address);
        self.draft.from_name = choice.name;
        self.draft.reply_to = choice.reply_to;
        if !same_account && let Some(old_id) = self.draft_id {
            // The draft lives in the old account's Drafts. Save it in the new one's first.
            let old_hash = self.saved_hash.take();
            self.draft_id = None;
            if self.autosave(cx) {
                self.mail.discard_draft(old_id);
            } else {
                self.draft_id = Some(old_id);
                self.saved_hash = old_hash;
            }
        }
        self.mark_dirty(cx);
    }

    /// On a `To`/`Cc` change: a trailing `,`/`;` commits a token, otherwise refresh suggestions.
    fn on_recipient_change(&mut self, to: bool, window: &mut Window, cx: &mut Context<Self>) {
        let input = if to {
            self.to_input.clone()
        } else {
            self.cc_input.clone()
        };
        let value = input.read(cx).value().to_string();
        if to {
            self.suggestions_generation = self.suggestions_generation.wrapping_add(1);
            self.suggestions.clear();
        }
        if value.ends_with([',', ';']) {
            let tokens = if to {
                &mut self.to_tokens
            } else {
                &mut self.cc_tokens
            };
            for part in value.split([',', ';']) {
                let part = part.trim();
                if !part.is_empty() {
                    tokens.push(Recipient {
                        name: None,
                        address: part.to_string(),
                    });
                }
            }
            input.update(cx, |state, cx| state.set_value("", window, cx));
            self.suggestions.clear();
        } else if to && !value.trim().is_empty() {
            let generation = self.suggestions_generation;
            let mail = self.mail.clone();
            let sender = self.draft.from_addr.clone();
            let task = cx.background_executor().spawn_guarded(async move {
                mail.suggest_contacts(sender.as_deref(), value.trim(), MAX_SUGGESTIONS)
            });
            cx.spawn(async move |this, cx| {
                let results = task.await;
                this.update(cx, |this, cx| {
                    if this.suggestions_generation == generation {
                        this.suggestions = results;
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        self.mark_dirty(cx);
        self.refresh_pgp_preflight(cx);
    }

    fn commit_suggestion(
        &mut self,
        contact: ContactRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.suggestions_generation = self.suggestions_generation.wrapping_add(1);
        self.to_tokens.push(Recipient {
            name: contact.name,
            address: contact.address,
        });
        self.suggestions.clear();
        let input = self.to_input.clone();
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.mark_dirty(cx);
        self.refresh_pgp_preflight(cx);
    }

    fn remove_token(&mut self, to: bool, index: usize, cx: &mut Context<Self>) {
        let tokens = if to {
            &mut self.to_tokens
        } else {
            &mut self.cc_tokens
        };
        if index < tokens.len() {
            tokens.remove(index);
        }
        self.mark_dirty(cx);
        self.refresh_pgp_preflight(cx);
    }

    fn collect(&self, cx: &App) -> Draft {
        let mut draft = self.draft.clone();
        draft.to = self.to_tokens.clone();
        draft
            .to
            .extend(recipient_input(&self.to_input.read(cx).value()));
        draft.cc = self.cc_tokens.clone();
        draft
            .cc
            .extend(recipient_input(&self.cc_input.read(cx).value()));
        draft.bcc = recipient_input(&self.bcc_input.read(cx).value());
        draft.subject = self.subject.read(cx).value().to_string();
        let body = self.body.read(cx).value().to_string();
        if self.rich {
            draft.body_text = snail_core::html::sanitize_document(&body).plain_text;
            draft.body_html = Some(body);
        } else {
            draft.body_text = body;
            draft.body_html = None;
        }
        draft.attachments = self.attachments.clone();
        draft
    }

    fn autosave(&mut self, cx: &mut Context<Self>) -> bool {
        let draft = self.collect(cx);
        let saved = compose::build_draft_raw(&draft).and_then(|raw| {
            self.mail.save_draft(
                self.draft_id.zip(self.saved_hash.as_deref()),
                draft.from_addr.as_deref(),
                &raw,
                if self.smime_encrypt {
                    Some(DraftEncryption::Smime)
                } else if self.pgp_encrypt {
                    Some(DraftEncryption::OpenPgp)
                } else {
                    None
                },
            )
        });
        match saved {
            Ok((id, hash)) => {
                let became_copy = self.draft_id.is_some_and(|previous| previous != id);
                self.draft_id = Some(id);
                self.saved_hash = Some(hash);
                self.saved_at = Some(Instant::now());
                self.dirty = false;
                self.save_failed = false;
                if became_copy {
                    self.pgp_error = Some(
                        tr("This draft changed elsewhere. Your edits were saved as a separate draft.").into(),
                    );
                }
                if let Some(hub) = crate::sync_model::SyncHub::global(cx) {
                    hub.update(cx, |hub, cx| hub.local_mail_changed(cx));
                }
                true
            }
            Err(error) => {
                self.dirty = false;
                self.save_failed = true;
                self.saved_at = None;
                self.pgp_error = Some(tr!(
                    "Draft was not saved. {error}",
                    error = words::error_text(&error)
                ));
                false
            }
        }
    }

    fn begin_send(&mut self, cx: &mut Context<Self>) {
        self.begin_delivery(None, false, cx);
    }

    fn schedule_send(&mut self, cx: &mut Context<Self>) {
        let value = self.schedule.read(cx).value().to_string();
        match schedule_epoch(&value, chrono::Local, chrono::Utc::now().timestamp()) {
            Ok(at) => self.begin_delivery(Some(at), false, cx),
            Err(error) => {
                self.pgp_error = Some(error.into());
                cx.notify();
            }
        }
    }

    fn begin_delivery(&mut self, at: Option<i64>, confirmed: bool, cx: &mut Context<Self>) {
        if self.preparing_pgp || self.send_at.is_some() {
            return;
        }
        if self.loading_files > 0 {
            self.pgp_error =
                Some(tr("Wait for the files to finish loading before sending.").into());
            cx.notify();
            return;
        }
        let draft = self.collect(cx);
        if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
            self.pgp_error = Some(tr("Enter at least one recipient.").into());
            cx.notify();
            return;
        }
        if !confirmed
            && draft.attachments.is_empty()
            && !draft.inline_images.iter().any(|image| {
                draft.body_text.contains(&image.marker())
                    || draft
                        .body_html
                        .as_deref()
                        .is_some_and(|html| html.contains(&format!("cid:{}", image.id)))
            })
            && compose::mentions_attachment(&draft.body_text)
        {
            self.send_without_attachment = Some(at);
            cx.notify();
            return;
        }
        self.send_without_attachment = None;
        self.delivery_at = at;
        if !self.autosave(cx) {
            cx.notify();
            return;
        }
        let Ok(raw) = compose::build_raw(&draft) else {
            self.pgp_error = Some(tr("Could not build this message").into());
            return;
        };
        let recipients = draft
            .to
            .iter()
            .chain(&draft.cc)
            .chain(&draft.bcc)
            .map(|recipient| recipient.address.clone())
            .collect::<Vec<_>>();
        if self.pgp_encrypt && self.pgp_preflight_pending {
            self.pgp_error = Some(tr("Still checking recipient encryption keys…").into());
            cx.notify();
            return;
        }
        if self.pgp_encrypt && !self.pgp_missing.is_empty() {
            self.pgp_error = Some(tr!(
                "Can't encrypt — key missing for {people}",
                people = self.pgp_missing.join(", ")
            ));
            cx.notify();
            return;
        }
        self.pgp_error = None;
        if !self.pgp_sign && !self.pgp_encrypt && !self.smime_sign && !self.smime_encrypt {
            self.prepared_raw = Some(raw);
            let seconds = if at.is_some() {
                0
            } else {
                crate::settings::undo_send_seconds(cx)
            };
            self.send_at = Some(Instant::now() + Duration::from_secs(seconds));
            cx.notify();
            return;
        }

        self.preparing_pgp = true;
        let mail = self.mail.clone();
        let sign = self.pgp_sign;
        let encrypt = self.pgp_encrypt;
        let (smime_sign, smime_encrypt) = (self.smime_sign, self.smime_encrypt);
        let from = draft.from_addr.unwrap_or_default();
        let task = cx.background_executor().spawn_guarded(async move {
            if smime_sign || smime_encrypt {
                mail.protect_smime(&raw, &from, &recipients, smime_sign, smime_encrypt)
            } else {
                mail.protect_outbound(&raw, &recipients, sign, encrypt)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.preparing_pgp = false;
                match result {
                    Ok(raw) => {
                        this.prepared_raw = Some(raw);
                        let seconds = if this.delivery_at.is_some() {
                            0
                        } else {
                            crate::settings::undo_send_seconds(cx)
                        };
                        this.send_at = Some(Instant::now() + Duration::from_secs(seconds));
                    }
                    Err(error) => {
                        this.pgp_error = Some(tr!(
                            "Could not secure message: {error}",
                            error = words::error_text(&error)
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn dispatch(&mut self, cx: &mut Context<Self>) -> bool {
        self.send_at = None;
        let Some(raw) = self.prepared_raw.take() else {
            return false;
        };
        let subject = self.subject.read(cx).value().to_string();
        let at = self.delivery_at.take();
        match self.mail.queue_compose_delivery(
            &raw,
            self.draft.from_addr.as_deref(),
            self.draft_id.zip(self.saved_hash.as_deref()),
            at,
            &subject,
        ) {
            Ok(()) => {
                self.draft_id = None;
                if let Some(hub) = crate::sync_model::SyncHub::global(cx) {
                    hub.update(cx, |hub, cx| {
                        hub.local_mail_changed(cx);
                        if at.is_none() {
                            hub.sync_now(cx);
                        }
                    });
                }
                true
            }
            Err(error) => {
                self.pgp_error = Some(tr!(
                    "Message was not queued. {error}",
                    error = words::error_text(&error)
                ));
                false
            }
        }
    }

    fn undo_send(&mut self, cx: &mut Context<Self>) {
        self.send_at = None;
        self.delivery_at = None;
        self.prepared_raw = None;
        cx.notify();
    }

    fn prepare_close(&mut self, cx: &mut Context<Self>) -> bool {
        if (self.dirty || self.save_failed) && !self.autosave(cx) {
            cx.notify();
            return false;
        }
        self.undo_send(cx);
        true
    }

    fn spelling_edit(&mut self, action: &SpellEdit, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.body.read(cx).value();
        if body.get(action.at.clone()) != Some(action.word.as_str()) {
            return;
        }
        if let Some(replacement) = action.replacement.clone() {
            self.body.update(cx, |state, cx| {
                state.set_selected_range(action.at.clone(), cx);
                state.replace(replacement, window, cx);
            });
            self.mark_dirty(cx);
        } else {
            self.spelling.learn(&action.word);
        }
        self.spelling.check(&self.body.read(cx).value());
        cx.notify();
    }

    fn check_spelling_soon(&mut self, cx: &mut Context<Self>) {
        self.spell_generation = self.spell_generation.wrapping_add(1);
        let generation = self.spell_generation;
        self.spelling.mistakes.clear();
        self.spell_geometry.borrow_mut().words.clear();
        let timer = cx.background_executor().timer(Duration::from_millis(250));
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this.spell_generation == generation {
                    this.spelling.check(&this.body.read(cx).value());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn spelling_menu(
        &self,
        mut menu: gpui_kit::component::native_menu::NativeMenu,
        window: &mut Window,
    ) -> gpui_kit::component::native_menu::NativeMenu {
        use gpui_kit::base::input::{Copy, Cut, Paste, SelectAll};
        // The widget holds its own state lease while invoking this menu callback. Use the
        // geometry captured during paint instead of trying to read the leased editor entity.
        let geometry = self.spell_geometry.borrow();
        let pos = window.mouse_position();
        if let Some((range, word)) = geometry
            .words
            .iter()
            .find(|(_, bounds)| bounds.contains(&pos))
            .and_then(|(at, _)| self.spelling.mistakes.iter().find(|(range, _)| range == at))
        {
            let options = self.spelling.suggestions(word);
            if options.is_empty() {
                menu = menu.menu_with_disabled(
                    tr("No spelling suggestions"),
                    true,
                    Box::new(SpellEdit {
                        at: range.clone(),
                        word: word.clone(),
                        replacement: None,
                    }),
                );
            }
            for option in options {
                menu = menu.menu(
                    option.clone(),
                    Box::new(SpellEdit {
                        at: range.clone(),
                        word: word.clone(),
                        replacement: Some(option),
                    }),
                );
            }
            menu = menu
                .menu(
                    tr("Learn word"),
                    Box::new(SpellEdit {
                        at: range.clone(),
                        word: word.clone(),
                        replacement: None,
                    }),
                )
                .separator();
        }
        let unselected = !geometry.selected;
        menu.menu_with_disabled(tr("Cut"), unselected, Box::new(Cut))
            .menu_with_disabled(tr("Copy"), unselected, Box::new(Copy))
            .menu(tr("Paste"), Box::new(Paste))
            .separator()
            .menu(tr("Select All"), Box::new(SelectAll))
    }

    fn attach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(paths) = rfd::FileDialog::new().pick_files() else {
            return;
        };
        self.attach_paths(paths, false, window, cx);
    }

    fn attach_paths(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        inline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loading_files += 1;
        cx.notify();
        let load = cx.background_executor().spawn_guarded(async move {
            use std::io::Read as _;
            let mut attachments = Vec::new();
            let mut failed = false;
            const MAX: u64 = 64 * 1024 * 1024;
            let mut total = 0;
            for path in paths.into_iter().take(64) {
                let Ok(meta) = path.metadata() else {
                    failed = true;
                    continue;
                };
                if !meta.is_file() || total + meta.len() > MAX {
                    failed = true;
                    continue;
                }
                let Ok(file) = std::fs::File::open(&path) else {
                    failed = true;
                    continue;
                };
                let mut bytes = Vec::new();
                if file.take(MAX - total + 1).read_to_end(&mut bytes).is_err()
                    || total + bytes.len() as u64 > MAX
                {
                    failed = true;
                    continue;
                }
                total += bytes.len() as u64;
                let filename = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("attachment")
                    .to_string();
                attachments.push(Attachment {
                    content_type: content_type_for(&filename).into(),
                    filename,
                    bytes,
                });
            }
            (attachments, failed)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (attachments, failed) = load.await;
            this.update_in(cx, |this, window, cx| {
                this.loading_files -= 1;
                if !attachments.is_empty() {
                    this.send_without_attachment = None;
                }
                if failed {
                    this.pgp_error = Some(
                        tr("Some files couldn’t be attached. Choose regular files under 64 MB total.").into(),
                    );
                }
                if inline {
                    for attachment in attachments {
                        if inline_type(&attachment.content_type) {
                            if let Some(marker) = this.add_inline(attachment, cx) {
                                this.body
                                    .update(cx, |state, cx| state.insert(marker, window, cx));
                            }
                        } else {
                            this.attachments.push(attachment);
                        }
                    }
                } else {
                    this.attachments.extend(attachments);
                }
                this.mark_dirty(cx);
            })
            .ok();
        })
        .detach();
    }

    fn place_at_image_drop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = window.mouse_position();
        self.body.update(cx, |state, cx| {
            let offset = gpui::EntityInputHandler::character_index_for_point(state, at, window, cx);
            let Some(offset) = offset else {
                return;
            };
            let text = state.value();
            let mut remaining = offset;
            let byte = text
                .char_indices()
                .find_map(|(byte, ch)| {
                    if remaining == 0 {
                        Some(byte)
                    } else {
                        remaining = remaining.saturating_sub(ch.len_utf16());
                        None
                    }
                })
                .unwrap_or(text.len());
            state.set_selected_range(byte..byte, cx);
        });
    }

    fn add_inline(&mut self, attachment: Attachment, cx: &mut Context<Self>) -> Option<String> {
        let total: usize = self
            .draft
            .inline_images
            .iter()
            .map(|item| item.image.bytes.len())
            .sum();
        if attachment.bytes.len() > 32 * 1024 * 1024
            || total.saturating_add(attachment.bytes.len()) > 64 * 1024 * 1024
        {
            self.pgp_error =
                Some(tr("Inline images must be under 32 MB each and 64 MB total.").into());
            cx.notify();
            return None;
        }
        let item = InlineImage {
            id: format!("{:032x}@snail", rand::random::<u128>()),
            image: attachment,
        };
        let marker = item.marker();
        self.draft.inline_images.push(item);
        self.send_without_attachment = None;
        self.mark_dirty(cx);
        Some(marker)
    }

    fn paste(&mut self, item: &ClipboardItem, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(image) = item.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::Image(image) => Some(image),
            _ => None,
        }) {
            if !inline_type(image.format.mime_type()) {
                self.pgp_error = Some(tr("Paste a PNG, JPEG, GIF or WebP image.").into());
                cx.notify();
            } else if image.bytes.len() > 32 * 1024 * 1024 {
                self.pgp_error = Some(tr("Inline images must be under 32 MB each.").into());
                cx.notify();
            } else if let Some(marker) = self.add_inline(
                Attachment {
                    filename: format!("Pasted image.{}", image.format.extension()),
                    content_type: image.format.mime_type().into(),
                    bytes: image.bytes.clone(),
                },
                cx,
            ) {
                self.body
                    .update(cx, |state, cx| state.replace(marker, window, cx));
            }
            return true;
        }
        if let Some(paths) = item.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(paths) => Some(paths),
            _ => None,
        }) {
            self.attach_paths(paths.paths().to_vec(), true, window, cx);
            return true;
        }
        false
    }

    /// The minimal format bar (E7.8): switch to rich mode and insert a tag at the caret.
    fn format(&mut self, tag: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.rich = true;
        let body = self.body.clone();
        let snippet = format!("<{tag}></{tag}>");
        body.update(cx, |state, cx| {
            state.insert(snippet, window, cx);
            state.focus(window, cx);
        });
        self.mark_dirty(cx);
    }

    /// Certificate validation/key selection can be expensive, so even the live preflight runs on
    /// the background executor. Its generation guard drops stale results while recipients change.
    fn refresh_pgp_preflight(&mut self, cx: &mut Context<Self>) {
        self.pgp_preflight_generation += 1;
        let generation = self.pgp_preflight_generation;
        if !self.pgp_encrypt {
            self.pgp_missing.clear();
            self.pgp_preflight_pending = false;
            return;
        }
        let draft = self.collect(cx);
        let recipients = draft
            .to
            .iter()
            .chain(&draft.cc)
            .chain(&draft.bcc)
            .map(|recipient| recipient.address.clone())
            .collect::<Vec<_>>();
        let mail = self.mail.clone();
        let discover = crate::settings::pgp(cx).wkd_discovery;
        self.pgp_preflight_pending = true;
        let task = cx.background_executor().spawn_guarded(async move {
            let mut missing = mail.missing_pgp_encryption_keys(&recipients);
            if discover {
                for address in &missing {
                    if let Err(error) = mail.discover_pgp_key(address) {
                        log::warn!("WKD lookup for {address} failed: {error:#}");
                    }
                }
                missing = mail.missing_pgp_encryption_keys(&recipients);
            }
            missing
        });
        cx.spawn(async move |this, cx| {
            let missing = task.await;
            this.update(cx, |this, cx| {
                if this.pgp_preflight_generation != generation {
                    return;
                }
                this.pgp_missing = missing;
                this.pgp_preflight_pending = false;
                this.pgp_error = if this.pgp_missing.is_empty() {
                    None
                } else {
                    Some(tr!(
                        "Can't encrypt — key missing for {people}",
                        people = this.pgp_missing.join(", ")
                    ))
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for Compose {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        if let Some(deadline) = self.send_at {
            if now >= deadline {
                if self.dispatch(cx) {
                    window.remove_window();
                    return div().into_any_element();
                }
            }
            cx.on_next_frame(window, |_this, _window, cx| cx.notify());
        } else if self.dirty {
            if self
                .last_edit
                .map_or(true, |edited| now.duration_since(edited) >= AUTOSAVE)
            {
                self.autosave(cx);
            } else {
                cx.on_next_frame(window, |_this, _window, cx| cx.notify());
            }
        }

        let palette = style::palette(cx);
        let image_body = self.body.read(cx).value();
        let active_images: Vec<_> = self
            .draft
            .inline_images
            .iter()
            .filter(|image| {
                image_body.contains(&image.marker())
                    || image_body.contains(&format!("cid:{}", image.id))
            })
            .collect();
        let inline_summary = (!active_images.is_empty()).then(|| {
            let size: usize = active_images
                .iter()
                .map(|image| image.image.bytes.len())
                .sum();
            let names = active_images
                .iter()
                .take(3)
                .map(|image| image.image.filename.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let total = self
                .attachments
                .iter()
                .map(|part| part.bytes.len())
                .sum::<usize>()
                + size;
            let note = if total.saturating_add(total / 3) > 20 * 1024 * 1024 {
                tr(" · large message, some providers may reject it")
            } else {
                ""
            };
            tr!(
                "{count} inline · {names} · {size} MB{note}",
                count = active_images.len(),
                names = names,
                size = words::decimal(size as f64 / (1024.0 * 1024.0), 1),
                note = note
            )
        });
        let spell_body = self.body.clone();
        let spell_geometry = self.spell_geometry.clone();
        let underlines = self
            .spelling
            .mistakes
            .iter()
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>();
        let spell_color = style::color(palette.colors.danger);
        let sending = self.send_at.is_some();
        let remaining = self
            .send_at
            .map(|deadline| deadline.saturating_duration_since(now).as_secs() + 1)
            .unwrap_or(0);

        let header_action = if self.preparing_pgp {
            style::text("Securing message…", TextRole::ButtonLabel, cx).into_any_element()
        } else if sending {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(style::text(
                    tr!("Sending in {remaining}s", remaining = remaining),
                    TextRole::ButtonLabel,
                    cx,
                ))
                .child(
                    div()
                        .id("compose-undo-send")
                        .px_3()
                        .py_1()
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong))
                        .text_color(style::color(palette.colors.secondary))
                        .on_press(cx.listener(|this, _, _w, cx| this.undo_send(cx)))
                        .child(style::text("Undo", TextRole::ButtonLabel, cx)),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .id("compose-close")
                        .px_3()
                        .py_1()
                        .rounded(px(palette.radii.button))
                        .border_1()
                        .border_color(style::color(palette.colors.border_strong))
                        .text_color(style::color(palette.colors.secondary))
                        .on_press(cx.listener(|this, _, window, cx| {
                            if this.prepare_close(cx) {
                                window.remove_window();
                            }
                        }))
                        .child(style::text("Cancel", TextRole::ButtonLabel, cx)),
                )
                .child(
                    div()
                        .id("compose-send")
                        .px_3()
                        .py_1()
                        .rounded(px(palette.radii.button))
                        .bg(style::color(palette.colors.accent_fill))
                        .text_color(style::color(palette.colors.on_accent))
                        .on_press(cx.listener(|this, _, _w, cx| this.begin_send(cx)))
                        .child(style::text("Send", TextRole::ButtonLabelFilled, cx)),
                )
                .into_any_element()
        };

        // Recipient tokens (7.2): pills, then the input for the next address.
        let tokens = |this: &Self,
                      to: bool,
                      list: &[Recipient],
                      input: &Entity<InputState>,
                      cx: &mut Context<Self>| {
            let palette = style::palette(cx);
            let mut row = div().flex().flex_wrap().items_center().gap_1();
            for (index, recipient) in list.iter().enumerate() {
                let valid = recipient.address.contains('@');
                let color = if valid {
                    palette.colors.accent_text
                } else {
                    palette.colors.danger
                };
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded(px(palette.radii.token))
                        .bg(style::color(palette.colors.accent_tint))
                        .text_size(px(12.0))
                        .text_color(style::color(color))
                        .child(spoken(
                            recipient
                                .name
                                .clone()
                                .unwrap_or_else(|| recipient.address.clone()),
                        ))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "remove-recipient-{index}-{}",
                                    recipient.address
                                )))
                                .named(tr!("Remove {name}", name = recipient.address))
                                .on_press(cx.listener(move |this, _, _w, cx| {
                                    this.remove_token(to, index, cx);
                                }))
                                .child("×"),
                        ),
                );
            }
            let _ = this;
            let _ = input;
            row.child(div().flex_1().min_w_0().child(reach::field(input)))
        };

        let field = |label: &'static str, content: AnyElement, cx: &mut Context<Self>| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_5()
                .py_2()
                .border_b_1()
                .border_color(style::color(palette.colors.border_soft))
                .child(div().w(px(52.0)).flex_none().child(style::text(
                    tr(label).to_string(),
                    TextRole::ComposeLabel,
                    cx,
                )))
                .child(div().flex_1().min_w_0().child(content))
        };

        let suggestions = if self.suggestions.is_empty() {
            None
        } else {
            Some(
                div()
                    .flex()
                    .flex_col()
                    .px_5()
                    .py_1()
                    .bg(style::color(palette.colors.card))
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .children(self.suggestions.clone().into_iter().enumerate().map(
                        |(index, contact)| {
                            let address = contact.address.clone();
                            div()
                                .id(("recipient-suggestion", index))
                                .px_2()
                                .py_1()
                                .rounded(px(palette.radii.control))
                                .text_size(px(12.0))
                                .text_color(style::color(palette.colors.secondary))
                                .hover(|this| {
                                    this.bg(style::color(snail_ui::theme::LIGHT.accent_tint))
                                })
                                .on_press(cx.listener(move |this, _, window, cx| {
                                    if let Some(contact) = this.suggestions.get(index).cloned() {
                                        this.commit_suggestion(contact, window, cx);
                                    }
                                }))
                                .child(match &contact.name {
                                    Some(name) => format!("{name} <{address}>"),
                                    None => address,
                                })
                        },
                    )),
            )
        };

        div()
            .id("compose-file-drop")
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.attach_paths(paths.paths().to_vec(), false, window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(style::color(palette.colors.canvas))
            .text_color(style::color(palette.colors.ink))
            .key_context("Global Compose")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, action: &SpellEdit, window, cx| {
                this.spelling_edit(action, window, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, action: &RunCommand, window, cx| {
                match action.0 {
                    CommandId::Send => this.begin_send(cx),
                    CommandId::Cancel => {
                        if this.prepare_close(cx) {
                            window.remove_window();
                        }
                    }
                    CommandId::Quit => cx.quit(),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(palette.metrics.titlebar_h))
                    .px_4()
                    .bg(style::color(palette.colors.chrome))
                    .border_b_1()
                    .border_color(style::color(palette.colors.border_hairline))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .when(cfg!(target_os = "macos"), |this| this.pl(px(78.0)))
                            .child(style::text(
                                if self.to_tokens.is_empty() {
                                    "New message"
                                } else {
                                    "Message"
                                },
                                TextRole::ListHeaderTitle,
                                cx,
                            ))
                            .when(self.saved_at.is_some() && !sending, |this| {
                                this.child(style::text(
                                    if self.pgp_encrypt || self.smime_encrypt {
                                        "Draft saved on this device"
                                    } else {
                                        "Draft saved"
                                    },
                                    TextRole::ReadingMeta,
                                    cx,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(!sending && !self.preparing_pgp, |this| {
                                this.child(compose_button(
                                    "Send Later…",
                                    cx.listener(|this, _, window, cx| {
                                        this.showing_schedule = !this.showing_schedule;
                                        if this.showing_schedule {
                                            this.schedule
                                                .update(cx, |input, cx| input.focus(window, cx));
                                        }
                                        cx.notify();
                                    }),
                                    cx,
                                ))
                            })
                            .child(header_action),
                    ),
            )
            .when(self.showing_schedule, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .px_5()
                        .py_2()
                        .child(style::text(
                            if crate::background::keeps_running(cx) {
                                "Uses your local time. Sends while Snail is running and online, even with its window closed."
                            } else {
                                "Uses your local time. Sends only while Snail is running and online."
                            },
                            TextRole::ReadingMeta,
                            cx,
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().w(px(180.)).child(reach::field(&self.schedule).named("Send at, year month day hour minute")))
                                .child(compose_button(
                                    "Schedule",
                                    cx.listener(|this, _, _, cx| this.schedule_send(cx)),
                                    cx,
                                )),
                        ),
                )
            })
            .when_some(self.send_without_attachment, |this, at| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_5()
                        .py_2()
                        .child(style::text(
                            "This message mentions an attachment but has none.",
                            TextRole::ReadingMeta,
                            cx,
                        ))
                        .child(compose_button(
                            "Attach…",
                            cx.listener(|this, _, window, cx| {
                                this.send_without_attachment = None;
                                this.attach(window, cx);
                                cx.notify();
                            }),
                            cx,
                        ))
                        .child(compose_button(
                            if at.is_some() {
                                "Schedule anyway"
                            } else {
                                "Send anyway"
                            },
                            cx.listener(move |this, _, _, cx| this.begin_delivery(at, true, cx)),
                            cx,
                        )),
                )
            })
            .child(field(
                "From",
                div()
                    .id("compose-from")
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .on_press(cx.listener(|this, _, _, cx| this.toggle_from_choices(cx)))
                    .child(style::text(
                        from_label(
                            self.draft.from_name.as_deref(),
                            self.draft.from_addr.as_deref().unwrap_or(tr("choose account")),
                        ),
                        TextRole::ComposeSubject,
                        cx,
                    ))
                    .child(style::text("Change", TextRole::ReadingMeta, cx))
                    .into_any_element(),
                cx,
            ))
            .when_some(self.from_choices.clone(), |this, choices| {
                this.child(
                    div()
                        .id("compose-from-choices")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .px_5()
                        .py_1()
                        .bg(style::color(palette.colors.card))
                        .border_b_1()
                        .border_color(style::color(palette.colors.border_soft))
                        .children(choices.into_iter().enumerate().map(|(index, choice)| {
                            div()
                                .id(("compose-from-choice", index))
                                .px_2()
                                .py_1()
                                .rounded(px(palette.radii.control))
                                .cursor_pointer()
                                .hover(|this| this.bg(style::color(palette.colors.accent_tint)))
                                .child(style::text(
                                    from_label(choice.name.as_deref(), &choice.address),
                                    TextRole::ButtonLabel,
                                    cx,
                                ))
                                .on_press(cx.listener(move |this, _, window, cx| {
                                    this.choose_from(choice.clone(), window, cx)
                                }))
                        }))
                        .child(style::text(
                            "Add addresses in Settings, under From addresses.",
                            TextRole::ReadingMeta,
                            cx,
                        )),
                )
            })
            .when_some(self.pgp_error.clone(), |this, error| {
                this.child(
                    div()
                        .px_5()
                        .py_2()
                        .bg(style::color(palette.colors.sunken))
                        .child(style::text(error, TextRole::ReadingMeta, cx)),
                )
            })
            .child(field(
                "To",
                tokens(self, true, &self.to_tokens.clone(), &self.to_input, cx).into_any_element(),
                cx,
            ))
            .when_some(suggestions, |this, suggestions| this.child(suggestions))
            .child(field(
                "Cc",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(tokens(
                        self,
                        false,
                        &self.cc_tokens.clone(),
                        &self.cc_input,
                        cx,
                    )))
                    .when(!self.show_bcc, |this| {
                        this.child(compose_button(
                            "Bcc",
                            cx.listener(|this, _, _, cx| {
                                this.show_bcc = true;
                                cx.notify();
                            }),
                            cx,
                        ))
                    })
                    .into_any_element(),
                cx,
            ))
            .when(self.show_bcc, |this| {
                this.child(field(
                    "Bcc",
                    reach::field(&self.bcc_input).into_any_element(),
                    cx,
                ))
            })
            .child(field(
                "Subject",
                reach::field(&self.subject)
                    .when(
                        snail_ui::html::first_strong_is_rtl(&self.subject.read(cx).value())
                            == Some(true),
                        |input| input.text_right(),
                    )
                    .into_any_element(),
                cx,
            ))
            .child(
                div()
                    .id("compose-inline-drop")
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        cx.stop_propagation();
                        this.place_at_image_drop(window, cx);
                        this.attach_paths(paths.paths().to_vec(), true, window, cx);
                    }))
                    .flex_1()
                    .min_h_0()
                    .px_5()
                    .py_3()
                    .child(
                        div()
                            .size_full()
                            .relative()
                            .child(
                                reach::text_area(&self.body)
                                    .size_full()
.with(|input| input
                                    .readonly(sending || self.preparing_pgp)
                                    .on_paste({
                                        let compose = cx.entity().downgrade();
                                        move |item, window, cx| {
                                            compose
                                                .update(cx, |this, cx| this.paste(item, window, cx))
                                                .unwrap_or(false)
                                        }
                                    })
                                    .context_menu({
                                        let compose = cx.entity().downgrade();
                                        move |menu, window, cx| match compose.upgrade() {
                                            Some(compose) => {
                                                compose.read(cx).spelling_menu(menu, window)
                                            }
                                            None => menu,
                                        }
                                    })),
                            )
                            .child(
                                gpui::canvas(
                                    |_, _, _| (),
                                    move |bounds, _, window, cx| {
                                        window.with_content_mask(
                                            Some(ContentMask { bounds }),
                                            |window| {
                                                let state = spell_body.read(cx);
                                                let mut geometry = spell_geometry.borrow_mut();
                                                geometry.words.clear();
                                                geometry.selected =
                                                    !state.selected_range().is_empty();
                                                for range in &underlines {
                                                    let Some(word) = state.range_to_bounds(range)
                                                    else {
                                                        continue;
                                                    };
                                                    if word.size.width <= px(0.)
                                                        || !bounds.intersects(&word)
                                                    {
                                                        continue;
                                                    }
                                                    geometry.words.push((range.clone(), word));
                                                    let mut x = word.left().max(bounds.left());
                                                    let right = word.right().min(bounds.right());
                                                    let mut high = false;
                                                    while x < right {
                                                        let top = word.bottom()
                                                            - px(if high { 3.5 } else { 2.5 });
                                                        window.paint_quad(fill(
                                                            Bounds::new(
                                                                point(x, top),
                                                                size(
                                                                    (right - x).min(px(2.)),
                                                                    px(1.),
                                                                ),
                                                            ),
                                                            spell_color,
                                                        ));
                                                        x += px(2.);
                                                        high = !high;
                                                    }
                                                }
                                            },
                                        );
                                    },
                                )
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full(),
                            ),
                    ),
            )
            .when_some(inline_summary, |this, info| {
                this.child(
                    div()
                        .px_5()
                        .pb_1()
                        .child(style::text(info, TextRole::ReadingMeta, cx)),
                )
            })
            .children(self.templates_panel(cx))
            .child(
                // Format bar (7.8) and attachments (7.7).
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .px_5()
                    .py_2()
                    .bg(style::color(palette.colors.sunken))
                    .border_t_1()
                    .border_color(style::color(palette.colors.border_soft))
                    .children(
                        [("B", "b"), ("I", "i"), ("List", "ul"), ("Link", "a")]
                            .into_iter()
                            .map(|(label, tag)| {
                                let tag = tag.to_string();
                                div().id(SharedString::from(format!("compose-format-{tag}")))
                                    .px_2()
                                    .py_1()
                                    .rounded(px(palette.radii.control))
                                    .text_size(px(12.0))
                                    .text_color(style::color(palette.colors.muted))
                                    .hover(|this| this.bg(style::color(palette.colors.card)))
                                    .on_press(cx.listener(move |this, _, window, cx| {
                                            this.format(&tag, window, cx)
                                        }))
                                    .child(spoken(label))
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        div().id("compose-pgp-sign")
                            .px_2()
                            .py_1()
                            .rounded(px(palette.radii.control))
                            .text_size(px(12.0))
                            .text_color(style::color(if self.pgp_sign {
                                palette.colors.accent
                            } else {
                                palette.colors.muted
                            }))
                            .hover(|this| this.bg(style::color(palette.colors.card)))
                            .on_press(cx.listener(|this, _, _w, cx| {
                                    this.pgp_sign = !this.pgp_sign;
                                    if this.pgp_sign {
                                        this.pgp_encrypt |= this.smime_encrypt;
                                        this.smime_sign = false;
                                        this.smime_encrypt = false;
                                        this.mark_dirty(cx);
                                        this.refresh_pgp_preflight(cx);
                                    }
                                    this.pgp_error = None;
                                    cx.notify();
                                }))
                            .child(spoken(if self.pgp_sign { "✓ Sign" } else { "Sign" })),
                    )
                    .child(
                        div().id("compose-pgp-encrypt")
                            .px_2()
                            .py_1()
                            .rounded(px(palette.radii.control))
                            .text_size(px(12.0))
                            .text_color(style::color(if self.pgp_encrypt {
                                palette.colors.accent
                            } else {
                                palette.colors.muted
                            }))
                            .hover(|this| this.bg(style::color(palette.colors.card)))
                            .on_press(cx.listener(|this, _, _w, cx| {
                                    this.pgp_encrypt = !this.pgp_encrypt;
                                    if this.pgp_encrypt {
                                        this.pgp_sign |= this.smime_sign;
                                        this.smime_sign = false;
                                        this.smime_encrypt = false;
                                    }
                                    this.mark_dirty(cx);
                                    this.pgp_error = None;
                                    this.refresh_pgp_preflight(cx);
                                    cx.notify();
                                }))
                            .child(spoken(if self.pgp_encrypt { "✓ Encrypt" } else { "Encrypt" })),
                    )
                    .child(compose_button(
                        if self.smime_sign {
                            "✓ S/MIME sign"
                        } else {
                            "S/MIME sign"
                        },
                        cx.listener(|this, _, _, cx| {
                            this.smime_sign = !this.smime_sign;
                            if this.smime_sign {
                                this.smime_encrypt |= this.pgp_encrypt;
                                this.pgp_sign = false;
                                this.pgp_encrypt = false;
                            }
                            this.pgp_error = None;
                            this.mark_dirty(cx);
                        }),
                        cx,
                    ))
                    .child(compose_button(
                        if self.smime_encrypt {
                            "✓ S/MIME encrypt"
                        } else {
                            "S/MIME encrypt"
                        },
                        cx.listener(|this, _, _, cx| {
                            this.smime_encrypt = !this.smime_encrypt;
                            if this.smime_encrypt {
                                this.smime_sign |= this.pgp_sign;
                                this.pgp_sign = false;
                                this.pgp_encrypt = false;
                            }
                            this.pgp_error = None;
                            this.mark_dirty(cx);
                        }),
                        cx,
                    ))
                    .child(compose_button(
                        if self.draft.request_receipt {
                            "✓ Ask for read receipt"
                        } else {
                            "Ask for read receipt"
                        },
                        cx.listener(|this, _, _, cx| {
                            this.draft.request_receipt = !this.draft.request_receipt;
                            this.mark_dirty(cx);
                        }),
                        cx,
                    ))
                    .child(compose_button(
                        "Templates",
                        cx.listener(|this, _, _, cx| this.toggle_templates(cx)),
                        cx,
                    ))
                    .child(
                        div().id("compose-attach")
                            .px_2()
                            .py_1()
                            .rounded(px(palette.radii.control))
                            .text_size(px(12.0))
                            .text_color(style::color(palette.colors.muted))
                            .hover(|this| this.bg(style::color(palette.colors.card)))
                            .on_press(cx.listener(|this, _, window, cx| this.attach(window, cx)))
                            .child(spoken("Attach…")),
                    )
                    .children(self.attachments.clone().into_iter().enumerate().map(
                        |(index, attachment)| {
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py_1()
                                .rounded(px(palette.radii.chip))
                                .bg(style::color(palette.colors.chrome))
                                .text_size(px(11.0))
                                .text_color(style::color(
                                    if attachment.bytes.len() > Attachment::WARN_BYTES {
                                        palette.colors.danger
                                    } else {
                                        palette.colors.secondary
                                    },
                                ))
                                .child(spoken(format!(
                                    "{} · {}",
                                    attachment.filename,
                                    human_size(attachment.bytes.len())
                                )))
                                .child(
                                    div().id(("remove-attachment", index)).named(tr!("Remove {name}", name = attachment.filename))
                                        .on_press(cx.listener(move |this, _, _w, cx| {
                                                if index < this.attachments.len() {
                                                    this.attachments.remove(index);
                                                }
                                                this.mark_dirty(cx);
                                            }))
                                        .child("×"),
                                )
                        },
                    )),
            )
            .into_any_element()
    }
}

fn compose_button(
    label: &'static str,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Stateful<Div> {
    let palette = style::palette(cx);
    div()
        .id(label)
        .px_2()
        .py_1()
        .rounded(px(palette.radii.button))
        .border_1()
        .border_color(style::color(palette.colors.border_strong))
        .on_press(click)
        .child(style::text(label, TextRole::ButtonLabel, cx))
}

fn from_label(name: Option<&str>, address: &str) -> String {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{name} <{address}>"),
        None => address.to_owned(),
    }
}

pub(crate) fn schedule_epoch<T: chrono::TimeZone>(
    value: &str,
    tz: T,
    now: i64,
) -> Result<i64, &'static str> {
    let date = chrono::NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M")
        .map_err(|_| "Use YYYY-MM-DD HH:MM in 24-hour local time.")?;
    let at = match tz.from_local_datetime(&date) {
        chrono::LocalResult::Single(at) => at.timestamp(),
        chrono::LocalResult::Ambiguous(_, _) => {
            return Err(tr(
                "That time occurs twice when the clocks change. Choose another time.",
            ));
        }
        chrono::LocalResult::None => {
            return Err(tr(
                "That local time does not exist when the clocks change. Choose another time.",
            ));
        }
    };
    if at <= now {
        return Err(tr("Choose a future delivery time."));
    }
    Ok(at)
}

fn inline_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn recipient_input(text: &str) -> Vec<Recipient> {
    text.split([',', ';'])
        .map(str::trim)
        .filter(|part| part.contains('@'))
        .map(|part| Recipient {
            name: None,
            address: part.to_owned(),
        })
        .collect()
}

fn content_type_for(filename: &str) -> &'static str {
    match filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "zip" => "application/zip",
        "doc" | "docx" => "application/msword",
        _ => "application/octet-stream",
    }
}

fn human_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let size = bytes as f64;
    if size >= MB {
        tr!("{number} MB", number = words::decimal(size / MB, 1))
    } else if size >= KB {
        tr!("{number} KB", number = words::decimal(size / KB, 0))
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::schedule_epoch;

    #[test]
    fn scheduling_uses_wall_time_and_rejects_past_times_and_dst_ambiguity() {
        let zone = chrono_tz::America::Chicago;
        let summer = schedule_epoch("2027-07-01 12:30", zone, 0).unwrap();
        let utc = chrono::DateTime::from_timestamp(summer, 0).unwrap();
        assert_eq!(utc.to_rfc3339(), "2027-07-01T17:30:00+00:00");
        assert!(schedule_epoch("2027-07-01 12:30", zone, summer).is_err());
        assert!(
            schedule_epoch("2027-03-14 02:30", zone, 0)
                .unwrap_err()
                .contains("does not exist")
        );
        assert!(
            schedule_epoch("2027-11-07 01:30", zone, 0)
                .unwrap_err()
                .contains("twice")
        );
        assert!(schedule_epoch("tomorrow at noon", zone, 0).is_err());
    }
}
