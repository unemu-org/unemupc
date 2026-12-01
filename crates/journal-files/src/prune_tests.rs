// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bounded file-read regression and opt-in release measurements for retention.
//! See persistent-media.md § Retention anchor and § Memory and hashing.

use super::*;
use crate::{FRAME_LEN, HEADER_LEN};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::io::BufWriter;
use std::time::Instant;

fn measure(writes: usize, close: bool, recovered: bool, bounded: bool) {
    let dir = TempDir::new();
    let path = dir.journal();
    let base_path = path.with_extension("img");
    let capacity = writes.clamp(128, 223_000);
    write_patterned_base(&base_path, capacity);
    let base = VerifiedBase::open(&base_path).unwrap();
    let mut output = BufWriter::with_capacity(1024 * 1024, File::create(&path).unwrap());
    output
        .write_all(&base.identity().encode().unwrap())
        .unwrap();
    let mut sequence = 0;
    let mut emit = |generation, record| {
        sequence += 1;
        output
            .write_all(
                &Frame {
                    sequence,
                    generation,
                    record,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
    };
    for value in [1u8, 2] {
        emit(
            u64::from(value),
            Record::Sector {
                lba: 0,
                bytes: Box::new([value; SECTOR_LEN]),
            },
        );
        emit(u64::from(value), Record::CommandEnd { sectors: 1 });
        emit(
            u64::from(value),
            Record::GenerationEnd {
                reason: ClosingReason::Checkpoint,
            },
        );
    }
    for start in (0..writes).step_by(16) {
        for index in start..(start + 16).min(writes) {
            emit(
                3,
                Record::Sector {
                    lba: (index % capacity) as u64,
                    bytes: Box::new([(index % 251) as u8; SECTOR_LEN]),
                },
            );
        }
        emit(
            3,
            Record::CommandEnd {
                sectors: (writes - start).min(16) as u64,
            },
        );
    }
    if !close {
        emit(
            3,
            Record::GenerationEnd {
                reason: ClosingReason::SessionEnd,
            },
        );
    }
    output.flush().unwrap();
    drop(output);
    let input_bytes = std::fs::metadata(&path).unwrap().len();
    let input_sha = Sha256::digest(std::fs::read(&path).unwrap());
    if close && !recovered {
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len((HEADER_LEN + 6 * FRAME_LEN) as u64)
            .unwrap();
    }
    let mut media =
        JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
            .unwrap()
            .with_retention(2);
    if close && !recovered {
        // Construct a live session without per-command fsync latency in the
        // fixture setup. The measured close still performs its real barriers.
        media.inner = media
            .inner
            .with_deferred_sync(Box::new(FixtureSync(Rc::new(Cell::new(0)))))
            .unwrap();
        for start in (0..writes).step_by(16) {
            let batch: Vec<_> = (start..(start + 16).min(writes))
                .map(|index| ((index % capacity) as u64, [(index % 251) as u8; SECTOR_LEN]))
                .collect();
            media.write_batch(&batch);
        }
        assert_eq!(Sha256::digest(std::fs::read(&path).unwrap()), input_sha);
    }
    crate::journal_file::IO_WORK.with(|work| work.set((0, 0)));
    #[cfg(feature = "test-support")]
    journal::codec::FRAME_WORK.with(|work| work.set((0, 0)));
    let start = Instant::now();
    if close {
        media
            .close_with(
                ClosingReason::SessionEnd,
                Rc::new(RefCell::new(crate::offline::HostIo)),
            )
            .unwrap();
    } else {
        media
            .prune_with(Rc::new(RefCell::new(crate::offline::HostIo)))
            .unwrap();
    }
    let elapsed = start.elapsed();
    let (reads, metadata) = crate::journal_file::IO_WORK.with(Cell::get);
    #[cfg(feature = "test-support")]
    let work = journal::codec::FRAME_WORK.with(Cell::get);
    #[cfg(not(feature = "test-support"))]
    let work = (0, 0);
    assert!(media.status().maintenance_failure().is_none());
    let bytes = std::fs::read(&path).unwrap();
    let output_sha = Sha256::digest(&bytes);
    eprintln!("prune writes={writes} close={close} recovered={recovered} input_bytes={input_bytes} frames={} elapsed_ms={:.3} reads={reads} metadata={metadata} decodes={} frame_hashes={} output_bytes={} input_sha={input_sha:x} output_sha={output_sha:x}", (input_bytes as usize - HEADER_LEN) / FRAME_LEN, elapsed.as_secs_f64()*1000.0, work.0, work.1, bytes.len());
    let scan = journal::scan_overlay_reader(
        &mut std::io::Cursor::new(&bytes),
        base.core(),
        base.byte_len(),
    )
    .unwrap();
    assert_eq!(scan.report.status, Status::Valid);
    assert_eq!(scan.report.generations.len(), 2);
    if bounded {
        assert!(
            reads <= 8 * (input_bytes as usize).div_ceil(1024 * 1024) + 32,
            "reads={reads}"
        );
        assert!(metadata <= 16, "metadata={metadata}");
        #[cfg(feature = "test-support")]
        assert!(
            work.0 <= 3 * ((input_bytes as usize - HEADER_LEN) / FRAME_LEN) + 16,
            "work={work:?}"
        );
        #[cfg(feature = "test-support")]
        assert!(
            work.1 <= 4 * ((input_bytes as usize - HEADER_LEN) / FRAME_LEN) + 32,
            "work={work:?}"
        );
    }
}

#[test]
fn pruning_reads_chunks_and_checks_metadata_at_boundaries() {
    for writes in [4096, 8192] {
        measure(writes, false, false, true);
        measure(writes, true, false, true);
        measure(writes, true, true, true);
    }
}

#[test]
#[ignore = "release throughput measurement with a 160 MB journal"]
fn realistic_prune_measurement() {
    measure(235_000, false, false, false);
    measure(235_000, true, false, false);
    measure(235_000, true, true, false);
}

#[test]
#[ignore = "release SHA-256 throughput measurement"]
fn sha256_throughput() {
    let bytes = vec![0x5a; 16 * 1024 * 1024];
    let start = Instant::now();
    let mut result = [0; 32];
    for _ in 0..64 {
        result = Sha256::digest(std::hint::black_box(&bytes)).into();
        std::hint::black_box(result);
    }
    eprintln!(
        "sha256 bytes={} MB_s={:.3} digest={result:02x?}",
        bytes.len() * 64,
        bytes.len() as f64 * 64.0 / 1e6 / start.elapsed().as_secs_f64()
    );
}

#[derive(Debug)]
struct FixtureSync(Rc<Cell<u64>>);
impl journal::SyncProgress for FixtureSync {
    fn snapshot(&self) -> (u64, Option<SinkFailure>) {
        (self.0.get(), None)
    }
}
impl journal::DeferredSync for FixtureSync {
    fn progress(&self) -> Rc<dyn journal::SyncProgress> {
        Rc::new(Self(self.0.clone()))
    }
    fn request(&self, sequence: u64) {
        self.0.set(sequence);
    }
    fn drain(&self) {}
    fn reset(&self, sequence: u64) {
        self.0.set(sequence);
    }
}

#[test]
fn retention_batch_rechecks_base_metadata_before_publication() {
    struct MutateBase(File);
    impl ToolIo for MutateBase {
        fn write_temporary(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
            self.0.seek(SeekFrom::Start(0))?;
            self.0.write_all(&[0x91; SECTOR_LEN])?;
            self.0
                .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))?;
            file.write_all(bytes)
        }
        fn sync(&mut self, _: &File, _: &'static str) -> io::Result<()> {
            panic!("changed base reached publication barriers")
        }
    }
    let dir = TempDir::new();
    let path = dir.journal();
    five_generations(&path);
    let base_path = path.with_extension("img");
    std::fs::write(&base_path, [0; 1024]).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    let mut media = JournalMedia::open_verified(&path, &base, 1024, SinkStatus::default())
        .unwrap()
        .with_retention(2);
    let original = std::fs::read(&path).unwrap();
    let file = OpenOptions::new().write(true).open(&base_path).unwrap();
    assert!(media
        .prune_with(Rc::new(RefCell::new(MutateBase(file))))
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(base.read_sector(0).is_err());
}

#[test]
fn retention_reads_earlier_replacement_bytes_after_the_last_write() {
    struct DamageEarlier;
    impl ToolIo for DamageEarlier {
        fn write_temporary(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
            file.write_all(bytes)?;
            if bytes.len() == FRAME_LEN {
                let frame = Frame::decode(bytes).unwrap();
                if frame.generation == 5 && matches!(frame.record, Record::GenerationEnd { .. }) {
                    let end = file.stream_position()?;
                    file.seek(SeekFrom::Start(HEADER_LEN as u64))?;
                    let mut earlier = [0; FRAME_LEN];
                    file.read_exact(&mut earlier)?;
                    let mut earlier = Frame::decode(&earlier).unwrap();
                    if let Record::Sector { bytes, .. } = &mut earlier.record {
                        bytes[0] = 0x99;
                    }
                    file.seek(SeekFrom::Start(HEADER_LEN as u64))?;
                    file.write_all(&earlier.encode().unwrap())?;
                    file.seek(SeekFrom::Start(end))?;
                }
            }
            Ok(())
        }
        fn sync(&mut self, _: &File, _: &'static str) -> io::Result<()> {
            panic!("damaged replacement reached publication barriers")
        }
    }
    let dir = TempDir::new();
    let path = dir.journal();
    five_generations(&path);
    let original = std::fs::read(&path).unwrap();
    let mut media = real_mount(&path).unwrap().with_retention(2);
    assert!(media
        .prune_with(Rc::new(RefCell::new(DamageEarlier)))
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

fn patterned_sector(lba: usize) -> [u8; SECTOR_LEN] {
    let mut bytes = [0; SECTOR_LEN];
    for (index, chunk) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&(lba as u64 ^ ((index as u64) << 32)).to_le_bytes());
    }
    bytes
}

fn write_patterned_base(path: &Path, sectors: usize) {
    let mut file = BufWriter::with_capacity(1024 * 1024, File::create(path).unwrap());
    for lba in 0..sectors {
        file.write_all(&patterned_sector(lba)).unwrap();
    }
    file.flush().unwrap();
}

#[test]
fn ordinary_alternating_base_reads_do_not_amplify_bytes() {
    let dir = TempDir::new();
    let path = dir.journal().with_extension("img");
    write_patterned_base(&path, 6145);
    let base = VerifiedBase::open(&path).unwrap();
    crate::overlay::BASE_READ_BYTES.with(|bytes| bytes.set(0));
    for lba in [0, 2048, 0, 2048, 0, 2048, 0, 2048] {
        assert_eq!(
            base.read_sector(lba).unwrap(),
            patterned_sector(lba as usize)
        );
    }
    let read = crate::overlay::BASE_READ_BYTES.with(Cell::get);
    assert_eq!(read, 8 * SECTOR_LEN, "ordinary reads fetched {read} bytes");
}

#[test]
fn retention_preserves_patterned_base_states_across_windows() {
    let dir = TempDir::new();
    let path = dir.journal();
    let base_path = path.with_extension("img");
    write_patterned_base(&base_path, 6145);
    let original_base = std::fs::read(&base_path).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    let mut output = base.identity().encode().unwrap().to_vec();
    let mut sequence = 0;
    let mut expected = original_base.clone();
    let mut retained_states = Vec::new();
    let generations = [
        vec![(0, [0x11; SECTOR_LEN]), (2047, [0x12; SECTOR_LEN])],
        vec![(2048, [0x21; SECTOR_LEN]), (4096, [0x22; SECTOR_LEN])],
        vec![
            (6144, [0x31; SECTOR_LEN]),
            (2048, patterned_sector(2048)),
            (0, [0x32; SECTOR_LEN]),
        ],
        vec![
            (2047, patterned_sector(2047)),
            (2048, [0x41; SECTOR_LEN]),
            (4096, patterned_sector(4096)),
            (0, patterned_sector(0)),
        ],
    ];
    for (index, writes) in generations.into_iter().enumerate() {
        let generation = index as u64 + 1;
        let count = writes.len() as u64;
        let mut records = Vec::new();
        for (lba, bytes) in writes {
            let start = lba * SECTOR_LEN;
            expected[start..start + SECTOR_LEN].copy_from_slice(&bytes);
            records.push(Record::Sector {
                lba: lba as u64,
                bytes: Box::new(bytes),
            });
        }
        records.push(Record::CommandEnd { sectors: count });
        records.push(Record::GenerationEnd {
            reason: if generation == 4 {
                ClosingReason::SessionEnd
            } else {
                ClosingReason::Checkpoint
            },
        });
        for record in records {
            sequence += 1;
            output.extend_from_slice(
                &Frame {
                    sequence,
                    generation,
                    record,
                }
                .encode()
                .unwrap(),
            );
        }
        if generation >= 3 {
            retained_states.push(expected.clone());
        }
    }
    std::fs::write(&path, output).unwrap();
    let mut media =
        JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
            .unwrap()
            .with_retention(2);
    media
        .prune_with(Rc::new(RefCell::new(crate::offline::HostIo)))
        .unwrap();
    assert!(media.status().maintenance_failure().is_none());
    let replacement = std::fs::read(&path).unwrap();
    let mut retained = 0;
    let mut anchor_lbas = Vec::new();
    for (index, bytes) in replacement[HEADER_LEN..]
        .as_chunks::<FRAME_LEN>()
        .0
        .iter()
        .enumerate()
    {
        let frame = Frame::decode(bytes).unwrap();
        if frame.generation == 3 {
            if let Record::Sector { lba, .. } = &frame.record {
                anchor_lbas.push(*lba);
            }
        }
        if let Record::GenerationEnd { reason } = frame.record {
            assert_eq!(frame.generation, retained as u64 + 3);
            assert_eq!(
                reason,
                if retained == 0 {
                    ClosingReason::RetentionAnchor
                } else {
                    ClosingReason::SessionEnd
                }
            );
            let prefix = &replacement[..HEADER_LEN + (index + 1) * FRAME_LEN];
            // Expectations come from applying fixture writes to the original
            // bytes, independently of the file-backed window and retention.
            let scan = scan(prefix, &original_base, original_base.len() as u64);
            assert_eq!(scan.report.status, Status::Valid);
            assert_eq!(scan.image.as_ref().unwrap(), &retained_states[retained]);
            retained += 1;
        }
    }
    assert_eq!(retained, 2);
    assert_eq!(anchor_lbas, [0, 2047, 4096, 6144]);
    assert_eq!(std::fs::read(&base_path).unwrap(), original_base);
}
