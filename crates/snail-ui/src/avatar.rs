//! Stable correspondent avatar colours (plan.md E5.6).
//!
//! The handoff starts with blue and sage. A tiny deterministic hash extends that idea without
//! persisting presentation state or allowing the same sender to change colour between launches.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvatarPalette {
    pub background: u32,
    pub foreground: u32,
}

pub const PALETTES: [AvatarPalette; 6] = [
    AvatarPalette {
        background: 0xd7e2f4,
        foreground: 0x2c5fb8,
    },
    AvatarPalette {
        background: 0xe2e4dc,
        foreground: 0x5b6a52,
    },
    AvatarPalette {
        background: 0xf2dddc,
        foreground: 0x8a4f4c,
    },
    AvatarPalette {
        background: 0xf1e4cc,
        foreground: 0x8a6428,
    },
    AvatarPalette {
        background: 0xe5def0,
        foreground: 0x66528a,
    },
    AvatarPalette {
        background: 0xd7e9e5,
        foreground: 0x2f6e65,
    },
];

pub fn palette(identity: &str) -> AvatarPalette {
    // FNV-1a is deliberately fixed rather than DefaultHasher, whose output is not a stable API.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in identity.trim().to_ascii_lowercase().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    PALETTES[hash as usize % PALETTES.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_correspondent_is_stable_across_case_and_whitespace() {
        assert_eq!(palette(" Maya@Example.com "), palette("maya@example.com"));
    }

    #[test]
    fn the_palette_is_extended_beyond_the_two_handoff_examples() {
        let distinct = [
            "a@example.com",
            "b@example.com",
            "c@example.com",
            "d@example.com",
        ]
        .map(palette);
        assert!(distinct.windows(2).any(|pair| pair[0] != pair[1]));
        assert!(distinct.iter().all(|value| PALETTES.contains(value)));
    }
}
