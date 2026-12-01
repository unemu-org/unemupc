// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-thread codec work counters for test-support builds. Keeping these
//! diagnostics separate keeps host test machinery outside the core path.
//! See persistent-media.md § Retention anchor and § Memory and hashing.

thread_local! {
    /// Per-thread frame decodes and frame checksum computations.
    pub static FRAME_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}
