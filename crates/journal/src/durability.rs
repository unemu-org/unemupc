// SPDX-License-Identifier: AGPL-3.0-or-later
//! Optional host durability capability; persistent-media.md § Background durability.

use crate::SinkFailure;
use std::rc::Rc;

/// Host-only progress observed at commands and frontend boundaries.
/// The snapshot never waits for a durability operation to finish.
pub trait SyncProgress: std::fmt::Debug {
    fn snapshot(&self) -> (u64, Option<SinkFailure>);
}

/// Optional deferred durability supplied beside a Record by a host adapter.
///
/// Requests cover the complete appended prefix through `sequence`; later
/// append-only writes may overlap sync. Drain must wait for all requests.
/// Truncation and replacement require a drain first. Reset rebases confirmed
/// command sequences after replacement. Drop must drain and release host work
/// before the Record and its stable lock are released. No guest or clock state
/// belongs to this capability. Records without it keep synchronous commands.
pub trait DeferredSync {
    fn progress(&self) -> Rc<dyn SyncProgress>;
    fn request(&self, sequence: u64);
    fn drain(&self);
    fn reset(&self, confirmed: u64);
}
