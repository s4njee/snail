//! Mail as it arrives (backlogv2 S3.3): parsing, attachments, invitations, newsletters and the
//! signed or encrypted wrappers, plus the two functions that decide what SMTP is told.

#![no_main]

use libfuzzer_sys::fuzz_target;
use snail_core::mime::{self, BodyPreference};
use snail_core::{newsletter, pgp_mime, privacy, smime_mime};

fuzz_target!(|data: &[u8]| {
    if let Ok(mail) = mime::parse_raw(data) {
        for index in 0..mail.attachments.len().min(16) {
            assert!(mime::attachment_bytes(data, index).is_some());
        }
        if let Some(plain) = &mail.plain {
            let _ = mime::fold_plain_quotes(plain);
            let _ = mime::decode_format_flowed(plain, true);
        }
        let preview = mail.preview.unwrap_or_default();
        assert!(preview.chars().count() <= mime::PREVIEW_CHARS);
    }
    let _ = mime::parse_raw_with_preference(data, BodyPreference::Plain);
    let _ = mime::inline_images(data);
    let _ = mime::calendar_invite(data);
    let _ = mime::draft_revision(data);
    if let Some(list) = newsletter::classify(data) {
        let _ = format!("{list:?}");
    }
    let _ = privacy::gmail_sender_warning(data);
    let _ = pgp_mime::envelope(data);
    let _ = pgp_mime::attached_public_keys(data);
    let _ = smime_mime::envelope(data);

    // Whoever is blind-copied must not be named in what the others receive.
    let _ = mime::smtp_envelope(data);
    let sent = mime::without_bcc(data);
    assert!(sent.len() <= data.len());
    assert_eq!(mime::without_bcc(&sent), sent);
});
