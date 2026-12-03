// SPDX-License-Identifier: AGPL-3.0-or-later
//! The lifecycle over contract records only; persistent-media.md § Locking
//! and retention. No file adapter is linked by this test binary.

use journal::{ClosingReason, JournalMedia, SinkStatus, VerifiedBase, SECTOR_LEN};
use unemu_core_api::test_support::MemoryStorage;
use unemu_core_api::{Error, ErrorKind, Storage};

#[test]
fn retention_uses_the_supplied_record_replacement_and_preserves_closed_bytes_on_failure() {
    let storage = MemoryStorage::new();
    let base = VerifiedBase::from_bytes(&[0; SECTOR_LEN]).unwrap();
    let mut journal = JournalMedia::open_record(
        storage.open("disk").unwrap(),
        &base,
        SECTOR_LEN as u64,
        SinkStatus::default(),
    )
    .unwrap()
    .with_retention(1);
    journal.write_batch(&[(0, [7; SECTOR_LEN])]);
    journal.checkpoint().unwrap();
    journal.write_batch(&[(0, [9; SECTOR_LEN])]);
    let mut calls = 0;
    journal
        .close_with(ClosingReason::Checkpoint, &mut |_| {
            calls += 1;
            Err(Error::new(
                ErrorKind::Storage,
                "injected replacement refusal",
            ))
        })
        .unwrap();
    assert_eq!(calls, 1);
    let failure = journal.status().maintenance_failure().unwrap();
    assert!(!failure.uncertain);
    assert!(failure.message.contains("injected replacement refusal"));
    assert!(journal.status().failure().is_none());
    let before = storage.contents("disk").unwrap();
    assert_eq!(
        journal::scan(&before, &[0; SECTOR_LEN], SECTOR_LEN as u64)
            .image
            .unwrap(),
        [9; SECTOR_LEN]
    );
    journal.finish().unwrap();
    let bytes = storage.contents("disk").unwrap();
    let scan = journal::scan(&bytes, &[0; SECTOR_LEN], SECTOR_LEN as u64);
    assert_eq!(scan.report.generations.len(), 1);
    assert_eq!(scan.report.generations[0].id, 3);
    assert_eq!(scan.image.unwrap(), [9; SECTOR_LEN]);
}

#[test]
fn unchanged_close_drains_and_reports_sync_failure_before_releasing_record() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use unemu_core_api::{Record, Replacement};

    struct ObservedRecord {
        inner: Box<dyn Record>,
        closing: Rc<Cell<bool>>,
        events: Rc<RefCell<Vec<&'static str>>>,
    }
    impl Record for ObservedRecord {
        fn size(&self) -> Result<u64, Error> {
            self.inner.size()
        }
        fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
            self.inner.read_at(offset, bytes)
        }
        fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
            self.events.borrow_mut().push("append");
            self.inner.append(bytes)
        }
        fn truncate(&mut self, size: u64) -> Result<(), Error> {
            self.inner.truncate(size)
        }
        fn sync(&mut self) -> Result<(), Error> {
            if self.closing.get() {
                self.events.borrow_mut().push("sync");
                Err(Error::new(
                    ErrorKind::Storage,
                    "injected close sync failure",
                ))
            } else {
                self.inner.sync()
            }
        }
        fn replace(&mut self) -> Result<Box<dyn Replacement>, Error> {
            self.inner.replace()
        }
    }
    impl Drop for ObservedRecord {
        fn drop(&mut self) {
            self.events.borrow_mut().push("release record");
        }
    }
    #[derive(Debug)]
    struct Drain(Rc<RefCell<Vec<&'static str>>>);
    impl journal::SyncProgress for Drain {
        fn snapshot(&self) -> (u64, Option<journal::SinkFailure>) {
            (0, None)
        }
    }
    impl journal::DeferredSync for Drain {
        fn progress(&self) -> Rc<dyn journal::SyncProgress> {
            Rc::new(Self(self.0.clone()))
        }
        fn request(&self, _: u64) {
            panic!("unchanged session requested command sync");
        }
        fn drain(&self) {
            self.0.borrow_mut().push("drain");
        }
        fn reset(&self, _: u64) {}
    }
    let storage = MemoryStorage::new();
    let base = VerifiedBase::from_bytes(&[0; SECTOR_LEN]).unwrap();
    let closing = Rc::new(Cell::new(false));
    let events = Rc::new(RefCell::new(Vec::new()));
    let status = SinkStatus::default();
    let media = JournalMedia::open_record(
        Box::new(ObservedRecord {
            inner: storage.open("disk").unwrap(),
            closing: closing.clone(),
            events: events.clone(),
        }),
        &base,
        SECTOR_LEN as u64,
        status.clone(),
    )
    .unwrap()
    .with_deferred_sync(Box::new(Drain(events.clone())))
    .unwrap();
    let original = storage.contents("disk").unwrap();
    events.borrow_mut().clear();
    closing.set(true);
    assert_eq!(media.finish().unwrap_err().operation, "command/end sync");
    assert!(status.failure().is_some());
    assert_eq!(storage.contents("disk").unwrap(), original);
    let events = events.borrow();
    let sync = events.iter().position(|event| *event == "sync").unwrap();
    assert!(sync > 0);
    assert!(events[..sync].iter().all(|event| *event == "drain"));
    assert_eq!(&events[sync..], &["sync", "release record"]);
}
