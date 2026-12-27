//! Production-to-DST requirements traceability marks (inspired by TigerBeetle `src/testing/marks.zig`).
//!
//! Production defensive branches invoke [`crate::dst_mark!`]. When the `dst-marks` Cargo feature
//! is disabled (default in all production and `wasm32` builds), `dst_mark!` expands to an empty
//! no-op with zero runtime overhead. When `dst-marks` is enabled (only in `canban-sim`), hits are
//! tracked in a thread-local counter map so parallel `--jobs N` simulation workers never interfere.
//!
//! Scenarios wrap targeted phases with [`check_mark`] and assert `.expect_hit()` or
//! `.expect_not_hit()` on the returned [`MarkScope`] guard.

/// `true` only when `canban-types` is built with the `dst-marks` feature (enabled by `canban-sim`).
pub const DST_MARKS_ENABLED: bool = cfg!(feature = "dst-marks");

#[cfg(feature = "dst-marks")]
mod imp {
    use std::{cell::RefCell, collections::BTreeMap};

    thread_local! {
        static MARKS: RefCell<BTreeMap<&'static str, u64>> = const { RefCell::new(BTreeMap::new()) };
    }

    #[inline]
    pub fn hit(name: &'static str) {
        MARKS.with(|cell| {
            let mut map = cell.borrow_mut();
            *map.entry(name).or_insert(0) += 1;
        });
    }

    #[inline]
    pub fn count(name: &'static str) -> u64 {
        MARKS.with(|cell| cell.borrow().get(name).copied().unwrap_or(0))
    }
}

/// Records a hit on the named traceability mark for the current thread.
///
/// Prefer invoking the [`crate::dst_mark!`] macro in production code so the call site compiles
/// away completely when the `dst-marks` feature is disabled.
#[cfg(feature = "dst-marks")]
#[inline]
pub fn hit(name: &'static str) {
    imp::hit(name);
}

#[cfg(not(feature = "dst-marks"))]
#[inline]
pub fn hit(_name: &'static str) {}

#[inline]
fn current_count(name: &'static str) -> u64 {
    #[cfg(feature = "dst-marks")]
    {
        imp::count(name)
    }
    #[cfg(not(feature = "dst-marks"))]
    {
        let _ = name;
        0
    }
}

/// Records a hit on a named production-to-DST traceability mark.
///
/// Compiles to a zero-overhead no-op unless `canban-types` is built with feature `dst-marks`.
#[cfg(feature = "dst-marks")]
#[macro_export]
macro_rules! dst_mark {
    ($name:literal) => {
        $crate::dst_marks::hit($name)
    };
}

/// Records a hit on a named production-to-DST traceability mark.
///
/// Compiles to a zero-overhead no-op unless `canban-types` is built with feature `dst-marks`.
#[cfg(not(feature = "dst-marks"))]
#[macro_export]
macro_rules! dst_mark {
    ($name:literal) => {};
}

/// Scoped RAII guard for asserting that a specific [`crate::dst_mark!`] was (or was not) hit
/// during a targeted DST scenario phase on the current thread.
#[derive(Debug)]
#[must_use = "call .expect_hit() or .expect_not_hit() on MarkScope"]
pub struct MarkScope {
    name: &'static str,
    baseline: u64,
}

impl MarkScope {
    /// Returns the mark name observed by this scope.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the number of hits recorded for this mark since this scope was created.
    pub fn hits(&self) -> u64 {
        current_count(self.name).saturating_sub(self.baseline)
    }

    /// Asserts that the mark was hit at least once since this scope was created, returning the
    /// hit count on success or a `MarkNotHit` error message otherwise.
    pub fn expect_hit(self) -> Result<u64, String> {
        let delta = self.hits();
        if delta > 0 {
            Ok(delta)
        } else {
            Err(format!(
                "MarkNotHit: expected dst_mark!({:?}) to be hit at least once, got 0 hits (dst_marks_enabled={})",
                self.name, DST_MARKS_ENABLED
            ))
        }
    }

    /// Asserts that the mark was NOT hit since this scope was created, returning `Ok(())` on
    /// success or a `MarkUnexpectedlyHit` error message otherwise.
    pub fn expect_not_hit(self) -> Result<(), String> {
        let delta = self.hits();
        if delta == 0 {
            Ok(())
        } else {
            Err(format!(
                "MarkUnexpectedlyHit: expected dst_mark!({:?}) not to be hit, got {delta} hit(s)",
                self.name
            ))
        }
    }
}

/// Begins a scoped observation of `dst_mark!(name)` on the current thread.
#[must_use = "call .expect_hit() or .expect_not_hit() on MarkScope"]
pub fn check_mark(name: &'static str) -> MarkScope {
    MarkScope {
        name,
        baseline: current_count(name),
    }
}
