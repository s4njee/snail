//! The monthly-pack reader (backlog E24.5): footer and table parsing on arbitrary files, and the
//! zstd and xz frame decoders on arbitrary frames sealed inside an otherwise well-formed pack, so
//! the bytes get past the checksums to the decoders.

#![no_main]

use std::path::PathBuf;
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use snail_core::archive::pack::{self, PackCodec, PackWriter};
use snail_core::cache::hash_bytes;

fn scratch() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::temp_dir().join(format!("snail-fuzz-pack-{}.snailpack", std::process::id()))
    })
}

fn read_back(bytes: &[u8]) {
    let path = scratch();
    std::fs::write(path, bytes).expect("write scratch pack");
    let _ = pack::verify(path);
    let _ = pack::read_all(path, |_, _| Ok(()));
}

fuzz_target!(|data: &[u8]| {
    // The whole input as a pack file.
    read_back(data);

    // [codec][logical: 3 bytes][message offset][message length][frame bytes…] as one frame.
    let [codec, a, b, c, offset, length, frame @ ..] = data else {
        return;
    };
    let codec = if codec & 1 == 0 {
        PackCodec::Zstd { level: 3 }
    } else {
        PackCodec::Xz {
            preset: 6,
            extreme: false,
        }
    };
    // Up to 16 MiB, so a frame that claims more than it holds is still cheap to reject.
    let logical = u32::from_le_bytes([*a, *b, *c, 0]);
    let (offset, length) = (u32::from(*offset), u32::from(*length));
    let messages = if offset + length <= logical {
        vec![(hash_bytes(frame), offset, length)]
    } else {
        Vec::new()
    };
    let mut writer = PackWriter::new(Vec::new(), codec);
    writer
        .add_compressed_frame(frame, logical, &messages)
        .expect("in-memory pack");
    let (bytes, _) = writer.finish().expect("in-memory pack");
    read_back(&bytes);
    let _ = codec.decompress(frame, logical as usize);
});
