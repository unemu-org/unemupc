// SPDX-License-Identifier: AGPL-3.0-or-later
//! Channel-controlled host durability tests; persistent-media.md § Background durability.

use crate::durability::{BackgroundSync, SyncHandle};
use journal::{Frame, JournalMedia, Record, SectorSource, SinkStatus, VerifiedBase, SECTOR_LEN};
use std::io;
use std::sync::{mpsc, Arc, Mutex};
use unemu_core_api as contract;
use unemu_core_api::{Error as HostError, Replacement};

#[derive(Default)]
struct Bytes {
    appended: Vec<u8>,
    durable: Vec<u8>,
    calls: usize,
    append_failure: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}
struct TestRecord(Arc<Mutex<Bytes>>, mpsc::Sender<&'static str>);
impl contract::Record for TestRecord {
    fn size(&self) -> Result<u64, HostError> {
        Ok(self.0.lock().unwrap().appended.len() as u64)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), HostError> {
        buf.copy_from_slice(&self.0.lock().unwrap().appended[offset as usize..][..buf.len()]);
        Ok(())
    }
    fn append(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        let failure = self.0.lock().unwrap().append_failure.take();
        if let Some((entered, release)) = failure {
            entered.send(()).unwrap();
            release.recv().unwrap();
            return Err(HostError::new(
                contract::ErrorKind::Storage,
                "injected append failure",
            ));
        }
        if matches!(
            Frame::decode(bytes).unwrap().record,
            Record::GenerationEnd { .. }
        ) {
            let _ = self.1.send("generation");
        }
        self.0.lock().unwrap().appended.extend_from_slice(bytes);
        Ok(())
    }
    fn truncate(&mut self, size: u64) -> Result<(), HostError> {
        let _ = self.1.send("truncate");
        self.0.lock().unwrap().appended.truncate(size as usize);
        Ok(())
    }
    fn sync(&mut self) -> Result<(), HostError> {
        let _ = self.1.send("barrier");
        let mut bytes = self.0.lock().unwrap();
        bytes.durable = bytes.appended.clone();
        Ok(())
    }
    fn replace(&mut self) -> Result<Box<dyn Replacement>, HostError> {
        let _ = self.1.send("replace");
        Ok(Box::new(TestReplacement(self.0.clone(), Vec::new())))
    }
}
impl Drop for TestRecord {
    fn drop(&mut self) {
        let _ = self.1.send("release");
    }
}
struct TestReplacement(Arc<Mutex<Bytes>>, Vec<u8>);
impl Replacement for TestReplacement {
    fn size(&self) -> Result<u64, HostError> {
        Ok(self.1.len() as u64)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), HostError> {
        buf.copy_from_slice(&self.1[offset as usize..][..buf.len()]);
        Ok(())
    }
    fn append(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        self.1.extend_from_slice(bytes);
        Ok(())
    }
    fn commit(self: Box<Self>) -> Result<(), HostError> {
        let mut bytes = self.0.lock().unwrap();
        bytes.appended = self.1.clone();
        bytes.durable = self.1;
        Ok(())
    }
}
struct Gate {
    bytes: Arc<Mutex<Bytes>>,
    events: mpsc::Sender<&'static str>,
    release: mpsc::Receiver<()>,
    fail_at: usize,
}
impl SyncHandle for Gate {
    fn sync(&mut self) -> io::Result<()> {
        let (call, snapshot) = {
            let mut bytes = self.bytes.lock().unwrap();
            bytes.calls += 1;
            (bytes.calls, bytes.appended.clone())
        };
        let _ = self.events.send("start");
        if call == 1 {
            self.release.recv().unwrap();
        }
        if call == self.fail_at {
            return Err(io::Error::other("injected background failure"));
        }
        self.bytes.lock().unwrap().durable = snapshot;
        let _ = self.events.send("durable");
        Ok(())
    }
}
struct Harness {
    journal: JournalMedia,
    bytes: Arc<Mutex<Bytes>>,
    events: mpsc::Receiver<&'static str>,
    sender: mpsc::Sender<&'static str>,
    release: mpsc::Sender<()>,
    progress: Arc<crate::durability::Progress>,
}
fn harness(fail_at: usize) -> Harness {
    let base = VerifiedBase::from_bytes(&[0; SECTOR_LEN]).unwrap();
    let header = base.identity().encode().unwrap().to_vec();
    let bytes = Arc::new(Mutex::new(Bytes {
        appended: header.clone(),
        durable: header,
        calls: 0,
        append_failure: None,
    }));
    let (sender, events) = mpsc::channel();
    let (release, receiver) = mpsc::channel();
    let journal = JournalMedia::mount(
        Box::new(TestRecord(bytes.clone(), sender.clone())),
        &base,
        SECTOR_LEN as u64,
        SinkStatus::default(),
        true,
    )
    .unwrap();
    let worker = BackgroundSync::start(
        Box::new(Gate {
            bytes: bytes.clone(),
            events: sender.clone(),
            release: receiver,
            fail_at,
        }),
        0,
    )
    .unwrap();
    let progress = worker.test_progress();
    let journal = journal.with_deferred_sync(Box::new(worker)).unwrap();
    Harness {
        journal,
        bytes,
        events,
        sender,
        release,
        progress,
    }
}

#[test]
fn blocked_sync_preserves_appended_commands_and_guest_bytes_and_coalesces() {
    let mut h = harness(0);
    h.journal.write_batch(&[(0, [1; SECTOR_LEN])]);
    assert_eq!(h.events.recv().unwrap(), "start");
    assert_eq!(h.journal.confirmed_sequence(), 0);
    for value in 2..=20 {
        h.journal.write_batch(&[(0, [value; SECTOR_LEN])]);
    }
    assert_eq!(h.journal.read_sector(0), [20; SECTOR_LEN]);
    assert!(!h.journal.write_protected());
    let appended = h.bytes.lock().unwrap().appended.clone();
    let scan = journal::scan(&appended, &[0; SECTOR_LEN], SECTOR_LEN as u64);
    assert_eq!(scan.image.unwrap(), [20; SECTOR_LEN]);
    assert_eq!(scan.report.last_durable_sequence, 40);
    assert_eq!(h.bytes.lock().unwrap().calls, 1);
    h.release.send(()).unwrap();
    h.journal.durability_barrier().unwrap();
    assert_eq!(h.bytes.lock().unwrap().calls, 2);
    assert_eq!(h.journal.confirmed_sequence(), 40);
    assert_eq!(h.bytes.lock().unwrap().durable, appended);
}

#[test]
fn background_failure_latches_confirmed_prefix_and_disables_later_output() {
    let mut h = harness(2);
    let status = h.journal.status();
    h.journal.write_batch(&[(0, [1; SECTOR_LEN])]);
    assert_eq!(h.events.recv().unwrap(), "start");
    h.release.send(()).unwrap();
    h.journal.durability_barrier().unwrap();
    assert_eq!(h.journal.confirmed_sequence(), 2);
    h.journal.write_batch(&[(0, [2; SECTOR_LEN])]);
    h.progress.await_failure();
    let before = h.bytes.lock().unwrap().appended.clone();
    h.journal.write_batch(&[(0, [3; SECTOR_LEN])]);
    let failure = status.failure().unwrap();
    assert_eq!(failure.operation, "command/end sync");
    assert_eq!(failure.last_confirmed_sequence, 2);
    assert_eq!(h.journal.durability_barrier().unwrap_err(), failure);
    assert_eq!(h.bytes.lock().unwrap().appended, before);
    assert_eq!(h.journal.read_sector(0), [3; SECTOR_LEN]);
    assert_eq!(h.journal.checkpoint().unwrap_err(), failure);
    assert_eq!(h.journal.finish().unwrap_err(), failure);
}

#[test]
fn published_background_failure_precedes_a_later_append_failure() {
    let mut h = harness(1);
    let status = h.journal.status();
    h.journal.write_batch(&[(0, [1; SECTOR_LEN])]);
    assert_eq!(h.events.recv().unwrap(), "start");
    let (entered, appending) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    h.bytes.lock().unwrap().append_failure = Some((entered, resume));
    let progress = h.progress.clone();
    let worker_release = h.release.clone();
    let controller = std::thread::spawn(move || {
        appending.recv().unwrap();
        worker_release.send(()).unwrap();
        progress.await_failure();
        release.send(()).unwrap();
    });
    h.journal.write_batch(&[(0, [2; SECTOR_LEN])]);
    controller.join().unwrap();
    let failure = status.failure().unwrap();
    assert_eq!(failure.operation, "command/end sync");
    assert_eq!(failure.message, "injected background failure");
    assert_eq!(failure.last_confirmed_sequence, 0);
    let appended = h.bytes.lock().unwrap().appended.clone();
    h.journal.write_batch(&[(0, [3; SECTOR_LEN])]);
    assert_eq!(h.bytes.lock().unwrap().appended, appended);
    assert_eq!(h.journal.read_sector(0), [3; SECTOR_LEN]);
    assert_eq!(h.journal.finish().unwrap_err(), failure);
    assert_eq!(status.failure().unwrap(), failure);
}

#[test]
fn every_session_barrier_waits_before_markers_replacement_and_lock_release() {
    for operation in [
        "barrier",
        "checkpoint",
        "finish",
        "eject",
        "retention",
        "drop",
    ] {
        let mut h = harness(0);
        if operation == "retention" {
            h.journal.set_retention_policy(1);
            h.journal.checkpoint().unwrap();
            while h.events.try_recv().is_ok() {}
        }
        h.journal.write_batch(&[(0, [9; SECTOR_LEN])]);
        assert_eq!(h.events.recv().unwrap(), "start");
        h.progress.observe_wait(h.sender.clone());
        let observer = std::thread::spawn(move || {
            let first = h.events.recv().unwrap();
            // Release even a mutant that emitted a marker instead of waiting.
            h.release.send(()).unwrap();
            assert_eq!(first, "wait", "{operation} skipped its pending sync");
            h.events
                .into_iter()
                .filter(|event| *event != "wait")
                .collect::<Vec<_>>()
        });
        match operation {
            "barrier" => {
                h.journal.durability_barrier().unwrap();
                drop(h.journal);
            }
            "checkpoint" | "retention" => {
                h.journal.checkpoint().unwrap();
                drop(h.journal);
            }
            "finish" => h.journal.finish().unwrap(),
            "eject" => {
                let (image, result) = h.journal.finish_readable();
                result.unwrap();
                assert_eq!(image.read_sector(0).unwrap(), [9; SECTOR_LEN]);
            }
            "drop" => drop(h.journal),
            _ => unreachable!(),
        }
        drop(h.sender);
        drop(h.progress);
        let order = observer.join().unwrap();
        assert_eq!(order[0], "durable", "{operation}: {order:?}");
        assert_eq!(order.last(), Some(&"release"));
        if operation == "retention" {
            assert!(order.contains(&"replace"));
        }
        let bytes = h.bytes.lock().unwrap();
        assert_eq!(bytes.durable, bytes.appended, "{operation}");
    }
}

#[test]
fn recovery_truncation_and_seal_are_synchronous_before_background_sync_is_enabled() {
    let mut h = harness(0);
    h.journal.write_batch(&[(0, [4; SECTOR_LEN])]);
    assert_eq!(h.events.recv().unwrap(), "start");
    h.release.send(()).unwrap();
    drop(h.journal);
    while h.events.try_recv().is_ok() {}
    h.bytes.lock().unwrap().appended.extend_from_slice(&[0; 7]);
    let base = VerifiedBase::from_bytes(&[0; SECTOR_LEN]).unwrap();
    let journal = JournalMedia::mount(
        Box::new(TestRecord(h.bytes.clone(), h.sender.clone())),
        &base,
        SECTOR_LEN as u64,
        SinkStatus::default(),
        false,
    )
    .unwrap();
    let order: Vec<_> = h.events.try_iter().collect();
    assert_eq!(order, ["truncate", "barrier", "generation", "barrier"]);
    assert_eq!(journal.confirmed_sequence(), 2);
    let bytes = h.bytes.lock().unwrap();
    assert_eq!(bytes.durable, bytes.appended);
    assert_eq!(journal.read_sector(0), [4; SECTOR_LEN]);
}

#[test]
fn drop_joins_and_preserves_background_failure_for_frontend_status() {
    let mut h = harness(1);
    let status = h.journal.status();
    h.journal.write_batch(&[(0, [8; SECTOR_LEN])]);
    assert_eq!(h.events.recv().unwrap(), "start");
    h.release.send(()).unwrap();
    drop(h.journal);
    let failure = status.failure().unwrap();
    assert_eq!(failure.operation, "command/end sync");
    assert_eq!(failure.last_confirmed_sequence, 0);
    assert_eq!(h.bytes.lock().unwrap().calls, 1);
}

#[test]
fn retention_rebases_confirmed_sequences_before_more_background_commands() {
    let mut h = harness(0);
    h.journal.set_retention_policy(1);
    h.journal.write_batch(&[(0, [1; SECTOR_LEN])]);
    assert_eq!(h.events.recv().unwrap(), "start");
    h.release.send(()).unwrap();
    h.journal.checkpoint().unwrap();
    h.journal.write_batch(&[(0, [2; SECTOR_LEN])]);
    h.journal.checkpoint().unwrap();
    assert_eq!(h.journal.confirmed_sequence(), 2);
    h.journal.write_batch(&[(0, [3; SECTOR_LEN])]);
    h.journal.durability_barrier().unwrap();
    assert_eq!(h.journal.confirmed_sequence(), 5);
    let bytes = h.bytes.lock().unwrap();
    assert_eq!(bytes.durable, bytes.appended);
    let scan = journal::scan(&bytes.durable, &[0; SECTOR_LEN], SECTOR_LEN as u64);
    assert_eq!(scan.image.unwrap(), [3; SECTOR_LEN]);
}
