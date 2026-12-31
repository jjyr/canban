//! TigerStyle always-on simulation invariant assertions shared across Canban crates.
//!
//! [`crate::dst_assert!`] and [`crate::dst_assert_eq!`] are active whenever `canban-types` is
//! built with the `dst-assert` Cargo feature OR with `debug_assertions` enabled (covering
//! `sim-release`, debug builds, and `vortex-lite`). In production release builds without
//! `dst-assert`, [`DST_ASSERT_ENABLED`] is `const false`, so the branch is eliminated with
//! zero runtime overhead while conditions still type-check across all build profiles.

/// `true` when `canban-types` is compiled with feature `dst-assert` or `debug_assertions`.
pub const DST_ASSERT_ENABLED: bool = cfg!(any(feature = "dst-assert", debug_assertions));

/// Asserts an unconditional invariant during deterministic simulation and debug builds.
///
/// Compiles to a dead branch eliminated by LLVM in production release builds (when neither
/// `canban-types/dst-assert` nor `debug_assertions` is enabled). The gate is evaluated inside
/// `canban-types`, so dependent crates need no feature flag of their own.
#[macro_export]
macro_rules! dst_assert {
    ($cond:expr $(,)?) => {
        if $crate::dst_assert::DST_ASSERT_ENABLED && !($cond) {
            panic!("DST invariant violated: {}", stringify!($cond));
        }
    };
    ($cond:expr, $($arg:tt)+) => {
        if $crate::dst_assert::DST_ASSERT_ENABLED && !($cond) {
            panic!("DST invariant violated: {}", format_args!($($arg)+));
        }
    };
}

/// Asserts equality of two values as an unconditional invariant during deterministic simulation
/// and debug builds.
#[macro_export]
macro_rules! dst_assert_eq {
    ($left:expr, $right:expr $(,)?) => {
        if $crate::dst_assert::DST_ASSERT_ENABLED {
            let (left_val, right_val) = (&($left), &($right));
            if *left_val != *right_val {
                panic!(
                    "DST invariant violated: `{} == {}` (left: {:?}, right: {:?})",
                    stringify!($left),
                    stringify!($right),
                    left_val,
                    right_val
                );
            }
        }
    };
    ($left:expr, $right:expr, $($arg:tt)+) => {
        if $crate::dst_assert::DST_ASSERT_ENABLED {
            let (left_val, right_val) = (&($left), &($right));
            if *left_val != *right_val {
                panic!(
                    "DST invariant violated: {} (left: {:?}, right: {:?})",
                    format_args!($($arg)+),
                    left_val,
                    right_val
                );
            }
        }
    };
}
