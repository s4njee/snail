//! vCards from an address book server (backlogv2 S3.3).

#![no_main]

use libfuzzer_sys::fuzz_target;
use snail_core::contacts::{MAX_PHOTO_BYTES, email_key};
use snail_core::providers::caldav::carddav::parse_card;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(contact) = parse_card("/fuzz.vcf".into(), &text) {
        assert!(
            contact
                .emails
                .iter()
                .all(|email| email_key(email).is_some())
        );
        assert!(
            contact
                .photo
                .is_none_or(|photo| photo.len() <= MAX_PHOTO_BYTES)
        );
    }
});
