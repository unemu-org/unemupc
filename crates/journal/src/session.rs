// SPDX-License-Identifier: AGPL-3.0-or-later
//! Journal sessions supplied by a mount; persistent-media.md § Integration.
use crate::{SinkFailure, SparseOverlay, VerificationReport, SECTOR_LEN};
/// A journal lifecycle with sector access and explicit boundary persistence.
/// Host adapters retain their record publication policy behind this interface.
/// Test hooks have defaults because Cargo can enable this crate's test support
/// without enabling fault injection in every adapter.
pub trait JournalSession {
    fn set_retention(&mut self, keep: u32);
    fn mount_report(&self) -> &VerificationReport;
    fn check_base(&self);
    fn read_sector(&self, lba: u64) -> [u8; SECTOR_LEN];
    /// Observation-only range; adapters without batching retain sector reads.
    fn read_batch(&self, first_lba: u64, sectors: &mut [[u8; SECTOR_LEN]]) {
        for (index, sector) in sectors.iter_mut().enumerate() {
            *sector = self.read_sector(first_lba + index as u64);
        }
    }
    fn write_batch(&mut self, sectors: &[(u64, [u8; SECTOR_LEN])]);
    fn write_protected(&self) -> bool;
    fn byte_len(&self) -> u64;
    fn checkpoint(&mut self) -> Result<(), SinkFailure>;
    fn finish_readable(self: Box<Self>) -> (SparseOverlay, Result<(), SinkFailure>);
    /// Panics when the adapter does not support output fault injection.
    #[cfg(feature = "test-support")]
    fn fail_output(self: Box<Self>) -> Box<dyn JournalSession> {
        panic!("output fault injection is not supported by this session")
    }
    /// File retention faults are separate from faults supplied by record storage.
    /// Panics when the adapter does not support retention fault injection.
    #[cfg(feature = "test-support")]
    fn fail_retention(self: Box<Self>, _operation: &'static str) -> Box<dyn JournalSession> {
        panic!("retention fault injection is not supported by this session")
    }
}
impl JournalSession for crate::JournalMedia {
    fn set_retention(&mut self, keep: u32) {
        self.set_retention_policy(keep);
    }
    fn mount_report(&self) -> &VerificationReport {
        crate::JournalMedia::mount_report(self)
    }
    fn check_base(&self) {
        crate::JournalMedia::check_base(self)
    }
    fn read_sector(&self, lba: u64) -> [u8; SECTOR_LEN] {
        crate::JournalMedia::read_sector(self, lba)
    }
    fn read_batch(&self, first_lba: u64, sectors: &mut [[u8; SECTOR_LEN]]) {
        crate::JournalMedia::read_batch(self, first_lba, sectors)
    }
    fn write_batch(&mut self, sectors: &[(u64, [u8; SECTOR_LEN])]) {
        crate::JournalMedia::write_batch(self, sectors)
    }
    fn write_protected(&self) -> bool {
        crate::JournalMedia::write_protected(self)
    }
    fn byte_len(&self) -> u64 {
        crate::JournalMedia::byte_len(self)
    }
    fn checkpoint(&mut self) -> Result<(), SinkFailure> {
        crate::JournalMedia::checkpoint(self)
    }
    fn finish_readable(self: Box<Self>) -> (SparseOverlay, Result<(), SinkFailure>) {
        crate::JournalMedia::finish_readable(*self)
    }
    #[cfg(feature = "test-support")]
    fn fail_output(self: Box<Self>) -> Box<dyn JournalSession> {
        Box::new((*self).with_failing_output())
    }
    #[cfg(feature = "test-support")]
    fn fail_retention(self: Box<Self>, _operation: &'static str) -> Box<dyn JournalSession> {
        // A record's storage supplies replacement faults, independently of files.
        self
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;

    struct UnsupportedSession;

    impl JournalSession for UnsupportedSession {
        fn set_retention(&mut self, _keep: u32) {
            unreachable!()
        }
        fn mount_report(&self) -> &VerificationReport {
            unreachable!()
        }
        fn check_base(&self) {
            unreachable!()
        }
        fn read_sector(&self, _lba: u64) -> [u8; SECTOR_LEN] {
            unreachable!()
        }
        fn write_batch(&mut self, _sectors: &[(u64, [u8; SECTOR_LEN])]) {
            unreachable!()
        }
        fn write_protected(&self) -> bool {
            unreachable!()
        }
        fn byte_len(&self) -> u64 {
            unreachable!()
        }
        fn checkpoint(&mut self) -> Result<(), SinkFailure> {
            unreachable!()
        }
        fn finish_readable(self: Box<Self>) -> (SparseOverlay, Result<(), SinkFailure>) {
            unreachable!()
        }
    }

    #[test]
    #[should_panic(expected = "output fault injection is not supported by this session")]
    fn unsupported_output_injection_panics() {
        let session: Box<dyn JournalSession> = Box::new(UnsupportedSession);
        let _ = session.fail_output();
    }

    #[test]
    #[should_panic(expected = "retention fault injection is not supported by this session")]
    fn unsupported_retention_injection_panics() {
        let session: Box<dyn JournalSession> = Box::new(UnsupportedSession);
        let _ = session.fail_retention("replace");
    }
}
