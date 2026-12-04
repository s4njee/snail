//! Backlog E20.6: mail read back from compressed storage is the mail that was stored. MIME,
//! HTML, attachments, inline images and PGP/MIME all see byte-identical originals, so signature
//! checks over the canonical signed entity cannot change.

use mail_builder::MessageBuilder;
use snail_core::cache::{CacheStore, Codec, ObjectFormat};
use snail_core::mime::{self, attachment_bytes};
use snail_core::pgp_mime::{CryptoEnvelope, canonicalize_signed_entity, envelope};

fn temp_cache(name: &str) -> (CacheStore, std::path::PathBuf) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("snail-e20-{name}-{}-{nonce}", std::process::id()));
    (CacheStore::new(root.clone()), root)
}

/// Pseudo-random bytes: an attachment that is already compressed (a JPEG, a ZIP).
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn html_with_attachments() -> Vec<u8> {
    MessageBuilder::new()
        .from(("Ada", "ada@example.com"))
        .to("me@example.com")
        .subject("Quarterly report")
        .message_id("report@example.com")
        .text_body("The report is attached.\n".repeat(50))
        .html_body(format!(
            "<p>The report <b>is attached</b>.</p><img src=\"cid:chart\">{}",
            "<p>Row of the table</p>".repeat(400)
        ))
        .inline("image/png", "chart", noise(40 * 1024))
        .attachment("application/zip", "report.zip", noise(2 * 1024 * 1024))
        .attachment(
            "text/csv",
            "rows.csv",
            "a,b,c\n1,2,3\n".repeat(5000).into_bytes(),
        )
        .write_to_vec()
        .unwrap()
}

fn same_parse(original: &[u8], stored: &[u8]) {
    let before = mime::parse_raw(original).unwrap();
    let after = mime::parse_raw(stored).unwrap();
    assert_eq!(before.subject, after.subject);
    assert_eq!(before.message_id, after.message_id);
    assert_eq!(before.plain, after.plain);
    assert_eq!(format!("{:?}", before.body), format!("{:?}", after.body));
    assert_eq!(before.attachments, after.attachments);
    for index in 0..before.attachments.len() {
        assert_eq!(
            attachment_bytes(original, index),
            attachment_bytes(stored, index),
            "attachment {index}"
        );
    }
}

#[test]
fn messages_read_back_from_compressed_storage_unchanged() {
    let (cache, root) = temp_cache("mime");
    let message = html_with_attachments();
    let hash = cache.put(&message).unwrap();
    let stored = cache.get(&hash).unwrap().unwrap();
    assert_eq!(stored, message, "byte for byte");
    assert!(matches!(
        cache.format(&hash).unwrap(),
        Some(ObjectFormat::Envelope {
            codec: Codec::Zstd,
            ..
        })
    ));
    same_parse(&message, &stored);
    let parsed = mime::parse_raw(&stored).unwrap();
    assert_eq!(parsed.attachments.len(), 3, "{:?}", parsed.attachments);
    assert!(
        parsed
            .attachments
            .iter()
            .any(|attachment| attachment.content_id.as_deref() == Some("chart"))
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn signed_messages_keep_their_canonical_signed_bytes() {
    let (cache, root) = temp_cache("pgp");
    for (name, fixture) in [
        (
            "GnuPG",
            include_bytes!("fixtures/gnupg-multipart-signed.eml").as_slice(),
        ),
        (
            "Thunderbird",
            include_bytes!("fixtures/thunderbird-multipart-signed.eml").as_slice(),
        ),
    ] {
        let hash = cache.put(fixture).unwrap();
        let stored = cache.get(&hash).unwrap().unwrap();
        assert_eq!(stored, fixture, "{name}");
        let (
            CryptoEnvelope::DetachedSigned {
                entity: before,
                signature: before_sig,
            },
            CryptoEnvelope::DetachedSigned {
                entity: after,
                signature: after_sig,
            },
        ) = (envelope(fixture), envelope(&stored))
        else {
            panic!("{name}: not recognized as multipart/signed");
        };
        // The bytes a signature is verified over, and the signature itself.
        assert_eq!(
            canonicalize_signed_entity(&before),
            canonicalize_signed_entity(&after),
            "{name}"
        );
        assert_eq!(before_sig, after_sig, "{name}");
        same_parse(fixture, &stored);
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn every_level_reads_back_and_old_plain_objects_still_read() {
    let (cache, root) = temp_cache("levels");
    let message = html_with_attachments();
    for level in [1, 3, 9, 19] {
        let encoded = snail_core::cache::encode(&message, level).unwrap();
        let hash = snail_core::cache::hash_bytes(&message);
        assert_eq!(
            snail_core::cache::decode_verified(&hash, &encoded).unwrap(),
            message,
            "level {level}"
        );
    }
    // A message cached before E20: plain bytes at the object's path.
    let legacy = b"From: a@example.com\r\nSubject: old\r\n\r\nstored before compression\r\n";
    let hash = snail_core::cache::hash_bytes(legacy);
    let path = cache.path(&hash);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, legacy).unwrap();
    assert_eq!(cache.get(&hash).unwrap().unwrap(), legacy);
    let _ = std::fs::remove_dir_all(root);
}
