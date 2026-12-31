//! Self-contained zero-float deterministic PRNG (`SplitMix64` seed expansion + `Xoshiro256++`)
//! and exact rational probability [`Ratio`], inspired by TigerBeetle's `src/stdx/prng.zig`.
//!
//! All probability and sampling operations use pure integer arithmetic (`u64` / `u128`),
//! avoiding floating-point rounding drift across platforms and compiler flags.

use std::fmt;

/// Exact rational probability `numerator / denominator` in `[0, 1]`.
///
/// Zero floating-point arithmetic is used anywhere in [`Ratio`] or [`Prng::chance`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratio {
    pub numerator: u64,
    pub denominator: u64,
}

impl Ratio {
    /// Constructs a validated probability ratio `numerator / denominator`.
    ///
    /// Panics if `denominator == 0` or `numerator > denominator`.
    pub const fn new(numerator: u64, denominator: u64) -> Self {
        assert!(denominator > 0, "Ratio denominator must be > 0");
        assert!(
            numerator <= denominator,
            "Ratio numerator must be <= denominator"
        );
        Self {
            numerator,
            denominator,
        }
    }

    /// Probability `0 / 1` (never fires).
    pub const fn zero() -> Self {
        Self {
            numerator: 0,
            denominator: 1,
        }
    }

    /// Probability `1 / 1` (always fires).
    pub const fn one() -> Self {
        Self {
            numerator: 1,
            denominator: 1,
        }
    }

    /// Percentage probability `percent / 100`.
    ///
    /// Panics if `percent > 100`.
    pub const fn percent(percent: u64) -> Self {
        Self::new(percent, 100)
    }

    /// Permille probability `permille / 1000`.
    ///
    /// Panics if `permille > 1000`.
    pub const fn permille(permille: u64) -> Self {
        Self::new(permille, 1000)
    }
}

impl fmt::Display for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.numerator, self.denominator)
    }
}

/// Deterministic 256-bit PRNG (`SplitMix64` seed expansion + `Xoshiro256++` step).
///
/// Completely self-contained with zero dependency on `rand` crate internals so streams
/// remain bit-for-bit identical across dependency upgrades.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prng {
    state: [u64; 4],
}

impl Prng {
    /// Initializes a `Prng` from a 64-bit seed using `SplitMix64` state expansion.
    pub fn from_seed(seed: u64) -> Self {
        let mut sm = seed;
        let mut splitmix64 = || {
            sm = sm.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = sm;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let state = [splitmix64(), splitmix64(), splitmix64(), splitmix64()];
        Self { state }
    }

    /// Advances the `Xoshiro256++` state and returns the next uniformly distributed `u64`.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = self.state[0]
            .wrapping_add(self.state[3])
            .rotate_left(23)
            .wrapping_add(self.state[0]);

        let t = self.state[1] << 17;

        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];

        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);

        result
    }

    /// Returns a uniform random `bool`.
    #[inline]
    pub fn bool(&mut self) -> bool {
        (self.next_u64() >> 63) != 0
    }

    /// Returns a uniform integer in `0..=max` using Lemire's unbiased rejection method.
    pub fn int_inclusive(&mut self, max: u64) -> u64 {
        if max == u64::MAX {
            return self.next_u64();
        }
        let range = max + 1;
        let range128 = range as u128;
        let mut m = (self.next_u64() as u128) * range128;
        let mut low = m as u64;
        if low < range {
            let threshold = range.wrapping_neg() % range;
            while low < threshold {
                m = (self.next_u64() as u128) * range128;
                low = m as u64;
            }
        }
        (m >> 64) as u64
    }

    /// Returns a uniform integer in `min..=max`.
    ///
    /// Panics if `min > max`.
    pub fn range_inclusive(&mut self, min: u64, max: u64) -> u64 {
        assert!(
            min <= max,
            "Prng::range_inclusive requires min ({min}) <= max ({max})"
        );
        min + self.int_inclusive(max - min)
    }

    /// Returns a uniform `usize` in `min..=max`.
    ///
    /// Panics if `min > max`.
    pub fn range_inclusive_usize(&mut self, min: usize, max: usize) -> usize {
        assert!(
            min <= max,
            "Prng::range_inclusive_usize requires min ({min}) <= max ({max})"
        );
        self.range_inclusive(min as u64, max as u64) as usize
    }

    /// Returns a uniform index in `0..len`.
    ///
    /// Panics if `len == 0`.
    pub fn index(&mut self, len: usize) -> usize {
        assert!(len > 0, "Prng::index requires len > 0");
        self.int_inclusive((len - 1) as u64) as usize
    }

    /// Selects a uniform random element from `slice`.
    ///
    /// Panics if `slice` is empty.
    pub fn choose<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        assert!(!slice.is_empty(), "Prng::choose requires a non-empty slice");
        &slice[self.index(slice.len())]
    }

    /// In-place Fisher-Yates shuffle of `slice`.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        let len = slice.len();
        if len <= 1 {
            return;
        }
        for i in (1..len).rev() {
            let j = self.int_inclusive(i as u64) as usize;
            slice.swap(i, j);
        }
    }

    /// Evaluates a Bernoulli trial with probability `ratio` using exact `u128`
    /// cross-multiplication (`draw * denominator < numerator * 2^64`).
    ///
    /// Guarantees:
    /// - `Ratio::zero()` ALWAYS returns `false`.
    /// - `Ratio::new(1, 1)` (or any `numerator == denominator`) ALWAYS returns `true`.
    /// - Zero floating-point operations and zero overflow for all `u64` inputs.
    pub fn chance(&mut self, ratio: Ratio) -> bool {
        assert!(ratio.denominator > 0, "Ratio denominator must be > 0");
        assert!(
            ratio.numerator <= ratio.denominator,
            "Ratio numerator ({}) exceeds denominator ({})",
            ratio.numerator,
            ratio.denominator
        );
        let draw = self.next_u64() as u128;
        draw * (ratio.denominator as u128) < ((ratio.numerator as u128) << 64)
    }

    /// Draws an index from `0..weights.len()` with probability proportional to `weights[i]`.
    ///
    /// Zero-weight entries are never selected. Panics if `weights` is empty or the sum of
    /// weights is zero.
    pub fn weighted_index(&mut self, weights: &[u64]) -> usize {
        assert!(
            !weights.is_empty(),
            "Prng::weighted_index requires non-empty weights"
        );
        let total: u128 = weights.iter().map(|&w| w as u128).sum();
        assert!(total > 0, "Prng::weighted_index requires total weight > 0");
        let target: u128 = if total <= (u64::MAX as u128) + 1 {
            self.int_inclusive((total - 1) as u64) as u128
        } else {
            // Unbiased rejection sampling over 128-bit uniform draws.
            let rem = u128::MAX % total;
            let limit = u128::MAX - rem;
            loop {
                let hi = self.next_u64() as u128;
                let lo = self.next_u64() as u128;
                let x = (hi << 64) | lo;
                if x < limit {
                    break x % total;
                }
            }
        };
        let mut acc: u128 = 0;
        for (idx, &w) in weights.iter().enumerate() {
            acc += w as u128;
            if target < acc {
                return idx;
            }
        }
        unreachable!("target ({target}) < total ({total}) guarantees a matching index")
    }
}
