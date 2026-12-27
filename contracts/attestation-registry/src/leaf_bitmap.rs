//! Pure bit arithmetic for the batch leaf-revocation bitmap (#821).
//!
//! A batch's revoked leaves are a set of indices, stored as 256-bit chunks:
//! leaf `i` is bit `i % 256` of chunk `i / 256`, least-significant bit of
//! byte 0 first. `MAX_BATCH_LEAVES` (1024) therefore needs at most four
//! chunks. Schema 4 used one `u128` per 128 leaves; two such segments fold
//! into one chunk.

/// Leaves tracked per chunk.
pub const CHUNK_BITS: u32 = 256;
/// Leaves tracked per legacy (schema 4) `u128` segment.
pub const LEGACY_SEGMENT_BITS: u32 = 128;
/// Legacy segments covered by one chunk.
pub const SEGMENTS_PER_CHUNK: u32 = CHUNK_BITS / LEGACY_SEGMENT_BITS;

/// One 256-leaf chunk of the bitmap.
pub type Chunk = [u8; 32];

/// The chunk holding `leaf_index`, and the leaf's bit within it.
pub const fn locate(leaf_index: u32) -> (u32, u32) {
    (leaf_index / CHUNK_BITS, leaf_index % CHUNK_BITS)
}

/// Whether `bit` (`< CHUNK_BITS`) is set.
pub fn contains(chunk: &Chunk, bit: u32) -> bool {
    chunk[(bit / 8) as usize] & (1 << (bit % 8)) != 0
}

/// Set `bit` (`< CHUNK_BITS`). Returns whether it was newly set, so callers
/// can tell a first revocation from a repeat.
pub fn insert(chunk: &mut Chunk, bit: u32) -> bool {
    let newly_set = !contains(chunk, bit);
    chunk[(bit / 8) as usize] |= 1 << (bit % 8);
    newly_set
}

/// OR a legacy segment into the half of the chunk it covers. `segment` is
/// relative to the chunk (`< SEGMENTS_PER_CHUNK`). Folding is idempotent.
pub fn fold_legacy(chunk: &mut Chunk, segment: u32, bits: u128) {
    let start = (segment * LEGACY_SEGMENT_BITS / 8) as usize;
    for (byte, legacy) in chunk[start..].iter_mut().zip(bits.to_le_bytes()) {
        *byte |= legacy;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    const LEAVES: u32 = 1024;
    const CHUNKS: usize = (LEAVES / CHUNK_BITS) as usize;

    fn members(chunks: &[Chunk; CHUNKS]) -> BTreeSet<u32> {
        (0..LEAVES)
            .filter(|leaf| {
                let (chunk, bit) = locate(*leaf);
                contains(&chunks[chunk as usize], bit)
            })
            .collect()
    }

    #[test]
    fn full_batch_fits_in_four_chunks() {
        assert_eq!(locate(LEAVES - 1), (3, 255));
    }

    proptest! {
        /// The bitmap is a set: same members, and `insert` reports novelty
        /// exactly as `BTreeSet::insert` does, so no leaf is counted twice.
        #[test]
        fn bitmap_matches_set_semantics(
            leaves in proptest::collection::vec(0..LEAVES, 0..200),
        ) {
            let mut chunks = [[0u8; 32]; CHUNKS];
            let mut set = BTreeSet::new();
            for leaf in leaves {
                let (chunk, bit) = locate(leaf);
                prop_assert_eq!(insert(&mut chunks[chunk as usize], bit), set.insert(leaf));
            }
            let ones: u32 = chunks.iter().flatten().map(|b| b.count_ones()).sum();
            prop_assert_eq!(ones as usize, set.len());
            prop_assert_eq!(members(&chunks), set);
        }

        /// Folding schema 4 segments preserves exactly the revoked leaves,
        /// and folding twice changes nothing.
        #[test]
        fn legacy_fold_preserves_the_set(
            leaves in proptest::collection::btree_set(0..LEAVES, 0..200),
        ) {
            let mut segments = [0u128; (LEAVES / LEGACY_SEGMENT_BITS) as usize];
            for leaf in &leaves {
                segments[(leaf / LEGACY_SEGMENT_BITS) as usize] |=
                    1u128 << (leaf % LEGACY_SEGMENT_BITS);
            }
            let mut chunks = [[0u8; 32]; CHUNKS];
            for _ in 0..2 {
                for (i, bits) in segments.iter().enumerate() {
                    let i = i as u32;
                    fold_legacy(
                        &mut chunks[(i / SEGMENTS_PER_CHUNK) as usize],
                        i % SEGMENTS_PER_CHUNK,
                        *bits,
                    );
                }
                prop_assert_eq!(&members(&chunks), &leaves);
            }
        }
    }
}
