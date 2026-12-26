//! RAII transactional failpoint scoping for Deterministic Simulation Testing (DST).
//!
//! [`FaultScope`] replaces manual `fp.arm(...)` + `before_fired` snapshot + `fp.disarm(...)`
//! boilerplate with lexical ownership:
//! - [`FaultScope::arm`] snapshots the current `fired` count and arms the failpoint.
//! - [`Drop`] automatically disarms the failpoint so early `?` returns or rejected branches
//!   can never leak an armed failpoint into subsequent simulation operations.
//! - Synchronous fault windows inspect [`FaultScope::fired`] / [`FaultScope::fired_delta`] or
//!   consume the guard via [`FaultScope::finish`] to disarm immediately and return whether it fired.
//! - Asynchronous handoff operations (where a background task hits a `FailOnce` failpoint after
//!   the triggering RPC returns) call [`FaultScope::commit`] once accepted, transferring ownership
//!   to the in-flight task while keeping automatic rollback disarm on failure or early return.

use std::sync::Arc;

use canban_types::{FailpointAction, Failpoints};

/// RAII transactional guard for a single armed failpoint on a [`Failpoints`] registry.
#[must_use = "FaultScope disarms immediately when dropped; bind it to a local or call .commit()/.finish()"]
pub struct FaultScope {
    fp: Arc<Failpoints>,
    name: String,
    before_fired: u64,
    disarm_on_drop: bool,
}

impl FaultScope {
    /// Snapshots the current `fired` count for `name`, arms `action` on `fp`,
    /// and returns a guard that automatically disarms `name` on drop unless
    /// [`FaultScope::commit`] or [`FaultScope::finish`] is called.
    pub fn arm(fp: Arc<Failpoints>, name: impl Into<String>, action: FailpointAction) -> Self {
        let name = name.into();
        let before_fired = fp.stats_for(&name).fired;
        fp.arm(name.clone(), action);
        Self {
            fp,
            name,
            before_fired,
            disarm_on_drop: true,
        }
    }

    /// Returns how many times this failpoint fired since this scope was armed.
    pub fn fired_delta(&self) -> u64 {
        self.fp
            .stats_for(&self.name)
            .fired
            .saturating_sub(self.before_fired)
    }

    /// Returns `true` if this failpoint fired at least once since this scope was armed.
    pub fn fired(&self) -> bool {
        self.fired_delta() > 0
    }

    /// Disarms the failpoint immediately and returns whether it fired during this scope.
    pub fn finish(mut self) -> bool {
        self.fp.disarm(&self.name);
        self.disarm_on_drop = false;
        self.fired()
    }

    /// Commits the armed failpoint for an accepted asynchronous operation so it remains
    /// armed after this guard drops (e.g. a `FailOnce` failpoint hit by a background task).
    pub fn commit(mut self) {
        self.disarm_on_drop = false;
    }
}

impl Drop for FaultScope {
    fn drop(&mut self) {
        if self.disarm_on_drop {
            self.fp.disarm(&self.name);
        }
    }
}
