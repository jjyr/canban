//! Imperative exhaustive state-space generator, ported from TigerBeetle's
//! `src/testing/exhaustigen.zig`.
//!
//! Enables small finite state machines, protocol interleavings, and permutations to be
//! exhaustively verified in a straightforward imperative loop without relying on random luck.
//!
//! ```ignore
//! let mut g = Gen::new();
//! while !g.done() {
//!     let flag = g.bool();
//!     let choice = g.int_inclusive(2);
//!     // verify invariant for (flag, choice)
//! }
//! ```

/// Imperative DFS enumerator over arbitrary finite decision trees.
#[derive(Clone, Debug, Default)]
pub struct Gen {
    started: bool,
    /// Stack of `(current_value, max_bound)` for each decision made along the active path.
    values: Vec<(u64, u64)>,
    /// Cursor into `values` during the current iteration.
    index: usize,
}

impl Gen {
    /// Creates a fresh exhaustive generator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Advances to the next path in the decision tree.
    ///
    /// Returns `false` while another combination remains to be explored, and `true` once the
    /// entire finite space has been exhaustively enumerated.
    pub fn done(&mut self) -> bool {
        if !self.started {
            self.started = true;
            self.index = 0;
            return false;
        }
        // Truncate any suffix beyond choices actually consumed on the previous iteration
        // so dynamic branching (different depths per branch) is handled cleanly.
        self.values.truncate(self.index);
        self.index = 0;

        while let Some((val, bound)) = self.values.last_mut() {
            if *val < *bound {
                *val += 1;
                return false;
            }
            self.values.pop();
        }
        true
    }

    /// Exhaustively enumerates every integer in `0..=bound`.
    pub fn int_inclusive(&mut self, bound: u64) -> u64 {
        assert!(
            self.started,
            "exhaustigen: Gen::done() must be called before drawing values"
        );
        if self.index < self.values.len() {
            let (val, prev_bound) = self.values[self.index];
            assert_eq!(
                prev_bound, bound,
                "exhaustigen: non-deterministic bound at choice {} (expected {}, got {})",
                self.index, prev_bound, bound
            );
            self.index += 1;
            val
        } else {
            self.values.push((0, bound));
            self.index += 1;
            0
        }
    }

    /// Exhaustively enumerates every integer in `min..=max`.
    ///
    /// Panics if `min > max`.
    pub fn range_inclusive(&mut self, min: u64, max: u64) -> u64 {
        assert!(
            min <= max,
            "exhaustigen: range_inclusive requires min ({min}) <= max ({max})"
        );
        min + self.int_inclusive(max - min)
    }

    /// Exhaustively enumerates every index in `0..len`.
    ///
    /// Panics if `len == 0`.
    pub fn index(&mut self, len: usize) -> usize {
        assert!(len > 0, "exhaustigen: index requires len > 0");
        self.int_inclusive((len - 1) as u64) as usize
    }

    /// Exhaustively enumerates `false` then `true`.
    pub fn bool(&mut self) -> bool {
        self.int_inclusive(1) == 1
    }

    /// Exhaustively enumerates every element of `slice`.
    ///
    /// Panics if `slice` is empty.
    pub fn choose<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        assert!(
            !slice.is_empty(),
            "exhaustigen: choose requires non-empty slice"
        );
        &slice[self.index(slice.len())]
    }

    /// Exhaustively enumerates all `slice.len()!` permutations of `slice` in place via
    /// Fisher-Yates swaps.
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
}
