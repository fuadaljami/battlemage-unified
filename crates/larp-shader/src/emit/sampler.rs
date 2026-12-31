//! Immediate samplers: the console's four sampler words (the GPU's public
//! `SQ_IMG_SAMP_WORD0-3` layout) as a D3D12 static sampler.
//!
//! Word 0: address modes x, y, z (bits 0-8, 3 each), log2 of the maximum
//! anisotropy (9-11), comparison function (12-14), reduction (29-30: 0
//! filtering, 1 minimum, 2 maximum). Word 1: minimum and maximum LOD
//! (0-11, 12-23, unsigned 4.8). Word 2: LOD bias (0-13, signed 5.8),
//! magnification and minification filters (20-21, 22-23: point, linear,
//! anisotropic point, anisotropic linear), mip filter (26-27: none, point,
//! linear). Word 3: border colour (30-31: transparent black, opaque black,
//! opaque white, custom).
//!
//! Comparison is the sampling instruction's, not the sampler's: the console
//! encodes a comparison function in every sampler (D3D's default, less or
//! equal, when unused).

/// A static sampler in D3D12 terms; the integers are the `D3D12_FILTER`,
/// `D3D12_TEXTURE_ADDRESS_MODE`, `D3D12_COMPARISON_FUNC` and
/// `D3D12_STATIC_BORDER_COLOR` values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticSampler {
    pub filter: u32,
    /// U, V, W.
    pub address: [u32; 3],
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border: u32,
    pub min_lod: f32,
    pub max_lod: f32,
}

// The floats come from fixed-point fields: never NaN.
impl Eq for StaticSampler {}

impl StaticSampler {
    /// Decodes the four sampler words.
    pub fn from_words(w: [u32; 4]) -> Self {
        let bits = |word: u32, at: u32, n: u32| word >> at & ((1 << n) - 1);
        // wrap, mirror, clamp, mirror once; the half-border modes have no
        // D3D form and become their nearest.
        let address = |m: u32| [1, 2, 3, 5, 3, 5, 4, 5][m as usize];
        let (mag, min, mip) = (bits(w[2], 20, 2), bits(w[2], 22, 2), bits(w[2], 26, 2));
        let reduction = match bits(w[0], 29, 2) {
            1 => 2,
            2 => 3,
            _ => 0,
        };
        let filter = if mag >= 2 || min >= 2 {
            0x55 | reduction << 7
        } else {
            (min & 1) << 4 | (mag & 1) << 2 | u32::from(mip == 2) | reduction << 7
        };
        let lod = |v: u32| v as f32 / 256.0;
        // Without a mip filter the base level is sampled.
        let (min_lod, max_lod) = if mip == 0 {
            (0.0, 0.0)
        } else {
            (lod(bits(w[1], 0, 12)), lod(bits(w[1], 12, 12)))
        };
        StaticSampler {
            filter,
            address: [0, 3, 6].map(|at| address(bits(w[0], at, 3))),
            mip_lod_bias: ((bits(w[2], 0, 14) << 18) as i32 >> 18) as f32 / 256.0,
            max_anisotropy: 1 << bits(w[0], 9, 3).min(4),
            comparison: bits(w[0], 12, 3) + 1,
            // shortcut: a custom border colour (type 3, a table entry) becomes
            // transparent black; upgrade when a title uses one.
            border: bits(w[3], 30, 2) % 3,
            min_lod,
            max_lod,
        }
    }

    /// The exact 10-word canonical representation matching `larp-gpu`'s static
    /// sampler table (`filter`, `address[0..3]`, `mip_lod_bias`, `max_anisotropy`,
    /// `comparison`, `border`, `min_lod`, `max_lod`).
    pub const fn to_words(&self) -> [u32; 10] {
        [
            self.filter,
            self.address[0],
            self.address[1],
            self.address[2],
            self.mip_lod_bias.to_bits(),
            self.max_anisotropy,
            self.comparison,
            self.border,
            self.min_lod.to_bits(),
            self.max_lod.to_bits(),
        ]
    }

    const fn from_canon_words(w: [u32; 10]) -> Self {
        Self {
            filter: w[0],
            address: [w[1], w[2], w[3]],
            mip_lod_bias: f32::from_bits(w[4]),
            max_anisotropy: w[5],
            comparison: w[6],
            border: w[7],
            min_lod: f32::from_bits(w[8]),
            max_lod: f32::from_bits(w[9]),
        }
    }
}

/// Canonical compute static samplers (`s0..s24`) for the native Windows Xe2
/// unified compute root signature (`INTEL_UNIFIED_CS_ROOT`).
///
/// Exact permutation of the 25 `TITLE` static samplers in measured compute
/// frequency order (`TITLE` indices `[3, 2, 0, 1, 6, 8, 4, 5, 9, 7, 13, 11,
/// 16, 17, 10, 15, 12, 23, 20, 24, 14, 18, 19, 21, 22]`), placing the top 16
/// (`99.94%` of compute sampler uses) inside Xe2's first 16-entry
/// `SAMPLER_STATE` block (`s0..s15`).
pub const CANONICAL_CS_SAMPLERS: [StaticSampler; 25] = [
    // s0..s15: top 16 compute static samplers
    StaticSampler::from_canon_words([0x14, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[3]
    StaticSampler::from_canon_words([0x0, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),  // TITLE[2]
    StaticSampler::from_canon_words([0x15, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[0]
    StaticSampler::from_canon_words([0x15, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[1]
    StaticSampler::from_canon_words([0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[6]
    StaticSampler::from_canon_words([0x95, 0x3, 0x3, 0x3, 0x0, 0x1, 0x4, 0x0, 0x0, 0x41400000]), // TITLE[8]
    StaticSampler::from_canon_words([0x95, 0x4, 0x4, 0x3, 0x0, 0x1, 0x4, 0x2, 0x0, 0x41400000]), // TITLE[4]
    StaticSampler::from_canon_words([0x15, 0x4, 0x4, 0x3, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000]), // TITLE[5]
    StaticSampler::from_canon_words([0x14, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[9]
    StaticSampler::from_canon_words([0x0, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),  // TITLE[7]
    StaticSampler::from_canon_words([0x14, 0x1, 0x1, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[13]
    StaticSampler::from_canon_words([0x0, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),  // TITLE[11]
    StaticSampler::from_canon_words([0x55, 0x3, 0x3, 0x3, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[16]
    StaticSampler::from_canon_words([0x55, 0x3, 0x3, 0x3, 0x0, 0x8, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[17]
    StaticSampler::from_canon_words([0x55, 0x1, 0x1, 0x1, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[10]
    StaticSampler::from_canon_words([0x14, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[15]
    // s16..s24: remaining 9 title samplers
    StaticSampler::from_canon_words([0x15, 0x3, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),        // TITLE[12]
    StaticSampler::from_canon_words([0x0, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),         // TITLE[23]
    StaticSampler::from_canon_words([0x15, 0x1, 0x1, 0x1, 0xbf000000, 0x1, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[20]
    StaticSampler::from_canon_words([0x15, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),        // TITLE[24]
    StaticSampler::from_canon_words([0x55, 0x4, 0x4, 0x4, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000]),        // TITLE[14]
    StaticSampler::from_canon_words([0x55, 0x1, 0x1, 0x1, 0xbfc00000, 0x2, 0x1, 0x0, 0x0, 0x41400000]), // TITLE[18]
    StaticSampler::from_canon_words([0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000]),        // TITLE[19]
    StaticSampler::from_canon_words([0x15, 0x3, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),        // TITLE[21]
    StaticSampler::from_canon_words([0x15, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000]),        // TITLE[22]
];

/// Returns the canonical compute sampler register (`0..25`) for `s` if it matches
/// an entry of [`CANONICAL_CS_SAMPLERS`] by its exact 10-word tuple.
pub fn canonical_cs_sampler_index(s: &StaticSampler) -> Option<u32> {
    let target = s.to_words();
    CANONICAL_CS_SAMPLERS
        .iter()
        .position(|c| c.to_words() == target)
        .map(|i| i as u32)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{CANONICAL_CS_SAMPLERS, StaticSampler, canonical_cs_sampler_index};

    #[test]
    fn canonical_cs_samplers_is_permutation_of_25_title_samplers() {
        // Exact 25 TITLE entries from `larp-gpu::pipeline::samplers::TITLE`.
        const TITLE: [[u32; 10]; 25] = [
            [0x15, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x15, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x0, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x14, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x95, 0x4, 0x4, 0x3, 0x0, 0x1, 0x4, 0x2, 0x0, 0x41400000],
            [0x15, 0x4, 0x4, 0x3, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
            [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x0, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x95, 0x3, 0x3, 0x3, 0x0, 0x1, 0x4, 0x0, 0x0, 0x41400000],
            [0x14, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x55, 0x1, 0x1, 0x1, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
            [0x0, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x15, 0x3, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x14, 0x1, 0x1, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x55, 0x4, 0x4, 0x4, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
            [0x14, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x55, 0x3, 0x3, 0x3, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
            [0x55, 0x3, 0x3, 0x3, 0x0, 0x8, 0x1, 0x0, 0x0, 0x41400000],
            [0x55, 0x1, 0x1, 0x1, 0xbfc00000, 0x2, 0x1, 0x0, 0x0, 0x41400000],
            [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
            [0x15, 0x1, 0x1, 0x1, 0xbf000000, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x15, 0x3, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x15, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x0, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
            [0x15, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
        ];
        const ORDER: [usize; 25] = [
            3, 2, 0, 1, 6, 8, 4, 5, 9, 7, 13, 11, 16, 17, 10, 15,
            12, 23, 20, 24, 14, 18, 19, 21, 22,
        ];

        assert_eq!(CANONICAL_CS_SAMPLERS.len(), 25);
        let words: Vec<[u32; 10]> = CANONICAL_CS_SAMPLERS.iter().map(StaticSampler::to_words).collect();
        let unique: HashSet<[u32; 10]> = words.iter().copied().collect();
        assert_eq!(unique.len(), 25, "all 25 canonical entries must be unique");

        let title_set: HashSet<[u32; 10]> = TITLE.into_iter().collect();
        assert_eq!(unique, title_set, "must be an exact permutation of TITLE");

        // Exact order check including top 16 hot set in s0..s15.
        for (slot, &title_idx) in ORDER.iter().enumerate() {
            assert_eq!(words[slot], TITLE[title_idx], "mismatch at s{slot} (TITLE[{title_idx}])");
            assert_eq!(
                canonical_cs_sampler_index(&CANONICAL_CS_SAMPLERS[slot]),
                Some(slot as u32),
                "round-trip lookup failed for s{slot}"
            );
        }

        // Comparison (`0x80`) entries (`s5`, `s6`) are in the top 16 and distinct from
        // non-comparison entries; toggling bit 0x80 must never collide with the opposite kind.
        let cmp_slots: Vec<usize> = CANONICAL_CS_SAMPLERS
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (s.filter & 0x80 != 0).then_some(i))
            .collect();
        assert_eq!(cmp_slots, vec![5, 6]);
        for &slot in &cmp_slots {
            let mut non_cmp = CANONICAL_CS_SAMPLERS[slot];
            non_cmp.filter &= !0x80;
            assert_ne!(canonical_cs_sampler_index(&non_cmp), Some(slot as u32));
        }
        let mut flipped = CANONICAL_CS_SAMPLERS[0];
        flipped.filter |= 0x80;
        assert_eq!(canonical_cs_sampler_index(&flipped), None);

        // Unlisted sampler (different max_lod) returns None.
        let mut unlisted = CANONICAL_CS_SAMPLERS[0];
        unlisted.max_lod = 8.0;
        assert_eq!(canonical_cs_sampler_index(&unlisted), None);
    }
}
