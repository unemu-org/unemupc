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
    crate::journal_file::IO_READ_VOLUME.with(|volume| volume.set((0, 0)));
    #[cfg(feature = "test-support")]
    journal::codec::FRAME_WORK.with(|work| work.set((0, 0)));
    let start = Instant::now();
    if close {
        media
            .close_with(
                if recovered {
                    ClosingReason::Checkpoint
                } else {
                    ClosingReason::SessionEnd
                },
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
    let (read_bytes, frame_reads) = crate::journal_file::IO_READ_VOLUME.with(Cell::get);
    #[cfg(feature = "test-support")]
    let work = journal::codec::FRAME_WORK.with(Cell::get);
    #[cfg(not(feature = "test-support"))]
    let work = (0, 0);
    assert!(media.status().maintenance_failure().is_none());
    let bytes = std::fs::read(&path).unwrap();
    let output_sha = Sha256::digest(&bytes);
    eprintln!("prune writes={writes} close={close} recovered={recovered} input_bytes={input_bytes} frames={} elapsed_ms={:.3} reads={reads} read_bytes={read_bytes} frame_reads={frame_reads} metadata={metadata} decodes={} frame_hashes={} output_bytes={} input_sha={input_sha:x} output_sha={output_sha:x}", (input_bytes as usize - HEADER_LEN) / FRAME_LEN, elapsed.as_secs_f64()*1000.0, work.0, work.1, bytes.len());
    let scan = journal::scan_overlay_reader(
        &mut std::io::Cursor::new(&bytes),
        base.core(),
        base.byte_len(),
    )
    .unwrap();
    assert_eq!(scan.report.status, Status::Valid);
    assert_eq!(scan.report.generations.len(), 2);
    if bounded {
        // Payload rereads trade read-ahead for bounded bytes. Keep the scan
        // call limit separately so many small frames cannot hide scan churn.
        assert!(
            reads - frame_reads <= 8 * (input_bytes as usize).div_ceil(1024 * 1024) + 32,
            "reads={reads}"
        );
        // One anchor emission and two maps at each of two retained points.
        assert!(
            frame_reads <= 5 * capacity + 32,
            "frame reads={frame_reads}"
        );
        assert!(
            read_bytes <= 8 * input_bytes as usize + 2 * 1024 * 1024,
            "read bytes={read_bytes}"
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
            for encoded in bytes.as_chunks::<FRAME_LEN>().0 {
                let frame = Frame::decode(encoded).unwrap();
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

fn many_anchor_fixture(path: &Path, base: &VerifiedBase, sectors: usize, restored: usize) {
    let mut output = BufWriter::new(File::create(path).unwrap());
    let header = Header {
        anchor_generation: 1,
        ..base.identity().clone()
    };
    output.write_all(&header.encode().unwrap()).unwrap();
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
    for lba in 0..sectors {
        emit(
            1,
            Record::Sector {
                lba: lba as u64,
                bytes: Box::new([0x55; SECTOR_LEN]),
            },
        );
    }
    emit(
        1,
        Record::CommandEnd {
            sectors: sectors as u64,
        },
    );
    emit(
        1,
        Record::GenerationEnd {
            reason: ClosingReason::RetentionAnchor,
        },
    );
    for lba in 0..restored {
        emit(
            2,
            Record::Sector {
                lba: lba as u64,
                bytes: Box::new([0; SECTOR_LEN]),
            },
        );
    }
    emit(
        2,
        Record::CommandEnd {
            sectors: restored as u64,
        },
    );
    emit(
        2,
        Record::GenerationEnd {
            reason: ClosingReason::Checkpoint,
        },
    );
    output.flush().unwrap();
}

#[test]
fn many_anchors_mount_and_prune_use_bounded_reads_and_metadata() {
    let dir = TempDir::new();
    let path = dir.journal();
    let base_path = path.with_extension("img");
    let sectors = 8193;
    File::create(&base_path)
        .unwrap()
        .set_len((sectors * SECTOR_LEN) as u64)
        .unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    let base =
        VerifiedBase::from_verified_source(Rc::new(base.core().clone()), base.identity().clone())
            .unwrap();
    let base =
        VerifiedBase::from_verified_source(Rc::new(base.clone()), base.identity().clone()).unwrap();
    many_anchor_fixture(&path, &base, sectors, sectors);
    let input_bytes = std::fs::metadata(&path).unwrap().len();
    crate::journal_file::IO_WORK.with(|work| work.set((0, 0)));
    let mut media =
        JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
            .unwrap()
            .with_retention(1);
    let mount = crate::journal_file::IO_WORK.with(Cell::get);
    eprintln!(
        "many_anchors mount_reads={} mount_metadata={}",
        mount.0, mount.1
    );
    assert!(mount.0 < 2 * sectors + 64, "mount reads={}", mount.0);
    assert!(mount.1 < 32, "mount metadata={}", mount.1);
    crate::journal_file::IO_WORK.with(|work| work.set((0, 0)));
    crate::journal_file::IO_READ_VOLUME.with(|volume| volume.set((0, 0)));
    media
        .prune_with(Rc::new(RefCell::new(crate::offline::HostIo)))
        .unwrap();
    let prune = crate::journal_file::IO_WORK.with(Cell::get);
    let (read_bytes, frame_reads) = crate::journal_file::IO_READ_VOLUME.with(Cell::get);
    eprintln!(
        "many_anchors prune_reads={} prune_metadata={} read_bytes={read_bytes} frame_reads={frame_reads}",
        prune.0, prune.1
    );
    assert!(prune.0 - frame_reads < 96, "prune reads={}", prune.0);
    assert!(frame_reads <= 3 * sectors + 32, "frame reads={frame_reads}");
    assert!(
        read_bytes <= 8 * input_bytes as usize + 2 * 1024 * 1024,
        "read bytes={read_bytes}"
    );
    assert!(prune.1 < 32, "prune metadata={}", prune.1);
    assert_eq!(media.read_sector(8192), [0; SECTOR_LEN]);
    drop(media);
    let scan =
        journal::scan_overlay_reader(&mut File::open(path).unwrap(), base.core(), base.byte_len())
            .unwrap();
    assert_eq!(scan.report.status, Status::Valid);
    assert_eq!(scan.overlay.unwrap().written_sectors(), 0);
}

#[test]
fn mount_batch_detects_base_change_after_anchor_reads() {
    struct ChangeAfterRead {
        journal: std::io::Cursor<Vec<u8>>,
        base: File,
    }
    impl Read for ChangeAfterRead {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let count = self.journal.read(bytes)?;
            if self.journal.position() == self.journal.get_ref().len() as u64 {
                self.base.seek(SeekFrom::Start(0))?;
                self.base.write_all(&[0x91; SECTOR_LEN])?;
                self.base
                    .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))?;
            }
            Ok(count)
        }
    }
    impl Seek for ChangeAfterRead {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.journal.seek(position)
        }
    }
    let dir = TempDir::new();
    let path = dir.journal();
    let base_path = path.with_extension("img");
    std::fs::write(&base_path, [0; 4096]).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    many_anchor_fixture(&path, &base, 8, 8);
    let mut reader = ChangeAfterRead {
        journal: std::io::Cursor::new(std::fs::read(path).unwrap()),
        base: OpenOptions::new().write(true).open(base_path).unwrap(),
    };
    let error = journal::scan_overlay_reader(&mut reader, base.core(), 4096).unwrap_err();
    assert!(error.to_string().contains("base file changed"));
}

#[test]
fn mount_batch_does_not_escape_into_readable_overlay() {
    let dir = TempDir::new();
    let path = dir.journal();
    let base_path = path.with_extension("img");
    std::fs::write(&base_path, [0; 4096]).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    many_anchor_fixture(&path, &base, 8, 8);
    let scan =
        journal::scan_overlay_reader(&mut File::open(path).unwrap(), base.core(), 4096).unwrap();
    let overlay = scan.overlay.unwrap();
    let mut file = OpenOptions::new().write(true).open(base_path).unwrap();
    file.write_all(&[0x91; SECTOR_LEN]).unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    assert!(overlay.read_sector(0).is_err());
    assert!(overlay.read_sector(7).is_err());
}

#[test]
#[ignore = "synthetic retention I/O timing; requires UNEMUPC_JOURNAL_MEASURE=1"]
fn journal_many_anchor_io_measurement() {
    // Golden runners include ignored tests; fixture creation needs a separate opt-in.
    if std::env::var("UNEMUPC_JOURNAL_MEASURE").as_deref() != Ok("1") {
        return;
    }
    #[derive(Default)]
    struct MeasuredIo {
        writes: usize,
        syscalls: usize,
        bytes: usize,
        write_time: std::time::Duration,
        syncs: Vec<(&'static str, std::time::Duration)>,
    }
    impl ToolIo for MeasuredIo {
        fn write_temporary(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
            let start = Instant::now();
            let mut remaining = bytes;
            while !remaining.is_empty() {
                self.syscalls += 1;
                match file.write(remaining) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => remaining = &remaining[n..],
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            self.write_time += start.elapsed();
            self.writes += 1;
            self.bytes += bytes.len();
            Ok(())
        }
        fn sync(&mut self, file: &File, role: &'static str) -> io::Result<()> {
            let start = Instant::now();
            crate::journal_file::platform_sync(file)?;
            self.syncs.push((role, start.elapsed()));
            Ok(())
        }
    }
    let sectors =
        std::env::var("UNEMUPC_JOURNAL_MEASURE_SECTORS").map_or(8193, |n| n.parse().unwrap());
    let dir = TempDir::new();
    let path = dir.journal();
    let base_path = path.with_extension("img");
    let size = if sectors >= 1_000_000 {
        7_999_488_000
    } else {
        8 * 1024 * 1024
    };
    File::create(&base_path).unwrap().set_len(size).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    let base =
        VerifiedBase::from_verified_source(Rc::new(base.core().clone()), base.identity().clone())
            .unwrap();
    let written = std::env::var("UNEMUPC_JOURNAL_MEASURE_WRITES").as_deref() == Ok("1");
    many_anchor_fixture(&path, &base, sectors, sectors / 20);
    let input = std::fs::metadata(&path).unwrap().len();
    let mut media = JournalMedia::open_verified(&path, &base, size, SinkStatus::default())
        .unwrap()
        .with_retention(2);
    if written {
        media.write_batch(&[(sectors as u64 - 1, [0x73; SECTOR_LEN])]);
    }
    let io = Rc::new(RefCell::new(MeasuredIo::default()));
    crate::journal_file::SYNC_CALLS.with(|count| count.set(0));
    crate::journal_file::WRITE_CALLS.with(|count| count.set(0));
    let start = Instant::now();
    media
        .close_with(ClosingReason::SessionEnd, io.clone())
        .unwrap();
    let elapsed = start.elapsed();
    let record_syncs = crate::journal_file::SYNC_CALLS.with(Cell::get);
    let record_writes = crate::journal_file::WRITE_CALLS.with(Cell::get);
    let io = io.borrow();
    assert!(media.status().maintenance_failure().is_none());
    let output = std::fs::metadata(&path).unwrap().len();
    if written {
        let frames = sectors - sectors / 20 + 5;
        assert_eq!(output, (HEADER_LEN + frames * FRAME_LEN) as u64);
        assert_eq!(io.writes, 1 + frames.div_ceil(1024 * 1024 / FRAME_LEN));
        assert!(io.syscalls >= io.writes);
        assert_eq!(record_writes, 1);
        assert_eq!(record_syncs, 2);
    } else {
        assert_eq!(output, input);
        assert_eq!(io.writes, 0);
        assert_eq!(record_writes, 0);
        assert_eq!(record_syncs, 1);
    }
    eprintln!("retention_io sectors={sectors} written={written} input_bytes={input} output_bytes={} elapsed_ms={:.3} writes={} write_syscalls={} bytes={} write_ms={:.3} record_syncs={record_syncs} record_write_syscalls={record_writes} replacement_syncs={:?}", std::fs::metadata(&path).unwrap().len(), elapsed.as_secs_f64()*1000.0, io.writes, io.syscalls, io.bytes, io.write_time.as_secs_f64()*1000.0, io.syncs);
}

#[test]
fn finish_with_writes_within_retention_only_appends_a_generation_marker() {
    struct NoReplacement;
    impl ToolIo for NoReplacement {
        fn write_temporary(&mut self, _: &mut File, _: &[u8]) -> io::Result<()> {
            panic!("retention within its limit created a replacement")
        }
        fn sync(&mut self, _: &File, _: &'static str) -> io::Result<()> {
            panic!("retention within its limit synchronized a replacement")
        }
    }
    let dir = TempDir::new();
    let path = dir.journal();
    let base = VerifiedBase::from_bytes(&[0; 4096]).unwrap();
    many_anchor_fixture(&path, &base, 8, 8);
    let mut media = JournalMedia::open_verified(&path, &base, 4096, SinkStatus::default())
        .unwrap()
        .with_retention(3);
    media.write_batch(&[(0, [0; SECTOR_LEN])]);
    let original = std::fs::read(&path).unwrap();
    crate::journal_file::SYNC_CALLS.with(|count| count.set(0));
    media
        .close_with(
            ClosingReason::SessionEnd,
            Rc::new(RefCell::new(NoReplacement)),
        )
        .unwrap();
    assert_eq!(crate::journal_file::SYNC_CALLS.with(Cell::get), 1);
    let closed = std::fs::read(path).unwrap();
    assert_eq!(closed.len(), original.len() + FRAME_LEN);
    assert_eq!(&closed[..original.len()], &original);
    assert!(media.status().maintenance_failure().is_none());
}

#[test]
fn unchanged_finish_preserves_history_and_reuses_next_generation() {
    for keep in [1, 2, 3] {
        let dir = TempDir::new();
        let path = dir.journal();
        let base = VerifiedBase::from_bytes(&[0; 4096]).unwrap();
        many_anchor_fixture(&path, &base, 8, 8);
        let original = std::fs::read(&path).unwrap();
        for _ in 0..2 {
            let media = JournalMedia::open_verified(&path, &base, 4096, SinkStatus::default())
                .unwrap()
                .with_retention(keep);
            crate::journal_file::SYNC_CALLS.with(|count| count.set(0));
            media.finish().unwrap();
            assert_eq!(crate::journal_file::SYNC_CALLS.with(Cell::get), 1);
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        let mut media =
            JournalMedia::open_verified(&path, &base, 4096, SinkStatus::default()).unwrap();
        media.write_batch(&[(0, [0; SECTOR_LEN])]);
        media.finish().unwrap();
        let media = JournalMedia::open_verified(&path, &base, 4096, SinkStatus::default()).unwrap();
        let generations = &media.mount_report().generations;
        assert_eq!(generations.len(), 3);
        assert_eq!(generations[2].id, 3);
        assert_eq!(generations[2].commands, 1);
    }
}

#[test]
fn new_unchanged_finish_keeps_header_and_explicit_empty_checkpoints() {
    let dir = TempDir::new();
    let path = dir.journal();
    let mut media = real_mount(&path).unwrap();
    media.write_batch(&[]);
    media.write_batch(&[(2, [1; SECTOR_LEN])]);
    media.finish().unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), HEADER_LEN as u64);
    let mut media = real_mount(&path).unwrap();
    media.checkpoint().unwrap();
    media.finish().unwrap();
    let media = real_mount(&path).unwrap();
    assert_eq!(media.mount_report().generations.len(), 1);
    assert_eq!(
        media.mount_report().generations[0].reason,
        ClosingReason::Checkpoint
    );
}

#[derive(Default)]
struct ChunkIo {
    sizes: Vec<usize>,
    fault: Option<(usize, usize, bool)>,
}
impl ToolIo for ChunkIo {
    fn write_temporary(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        let position = self.sizes.len();
        self.sizes.push(bytes.len());
        if let Some((at, cut, torn)) = self.fault {
            if position == at {
                assert!(
                    bytes.len() > FRAME_LEN,
                    "fault must hit a coalesced frame chunk"
                );
                file.write_all(&bytes[..cut.min(bytes.len())])?;
                return if torn {
                    Ok(())
                } else {
                    Err(io::Error::other("partial chunk"))
                };
            }
        }
        file.write_all(bytes)
    }
}

fn chunk_fixture(path: &Path) -> VerifiedBase {
    let base = VerifiedBase::from_bytes(&vec![0; 5000 * SECTOR_LEN]).unwrap();
    many_anchor_fixture(path, &base, 5000, 250);
    base
}

#[test]
fn retention_coalesces_frames_into_bounded_appends() {
    let dir = TempDir::new();
    let path = dir.journal();
    let base = chunk_fixture(&path);
    let mut media =
        JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
            .unwrap()
            .with_retention(1);
    let io = Rc::new(RefCell::new(ChunkIo::default()));
    media.prune_with(io.clone()).unwrap();
    let sizes = &io.borrow().sizes;
    assert_eq!(sizes, &[HEADER_LEN, 1_048_320, 1_048_320, 944_640]);
    let scan = journal::scan_overlay_reader(
        &mut File::open(&path).unwrap(),
        base.core(),
        base.byte_len(),
    )
    .unwrap();
    assert_eq!(scan.report.status, Status::Valid);
    assert_eq!(scan.report.generations.len(), 1);
    assert_eq!(scan.report.generations[0].id, 2);
    let image = scan.overlay.unwrap();
    for lba in 0..5000 {
        assert_eq!(
            image.read_sector(lba).unwrap(),
            if lba < 250 {
                [0; SECTOR_LEN]
            } else {
                [0x55; SECTOR_LEN]
            }
        );
    }
}

#[test]
fn retention_partial_and_torn_chunks_preserve_old_authority() {
    for at in 1..=3 {
        let length = if at == 3 { 944_640 } else { 1_048_320 };
        for cut in [0, 1, FRAME_LEN - 1, FRAME_LEN, length / 2, length - 1] {
            for torn in [false, true] {
                let dir = TempDir::new();
                let path = dir.journal();
                let base = chunk_fixture(&path);
                let original = std::fs::read(&path).unwrap();
                let mut media = JournalMedia::open_verified(
                    &path,
                    &base,
                    base.byte_len(),
                    SinkStatus::default(),
                )
                .unwrap()
                .with_retention(1);
                let io = Rc::new(RefCell::new(ChunkIo {
                    fault: Some((at, cut, torn)),
                    ..Default::default()
                }));
                assert!(
                    media.prune_with(io.clone()).is_err(),
                    "at={at} cut={cut} torn={torn}"
                );
                assert_eq!(io.borrow().sizes[at], length);
                assert_eq!(std::fs::read(&path).unwrap(), original);
                assert!(!media.status().maintenance_failure().unwrap().uncertain);
                drop(media);
                let media = JournalMedia::open_verified(
                    &path,
                    &base,
                    base.byte_len(),
                    SinkStatus::default(),
                )
                .unwrap();
                assert_eq!(media.mount_report().generations.len(), 2);
                assert_eq!(media.read_sector(4999), [0x55; SECTOR_LEN]);
                media.finish().unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), original);
            }
        }
    }
}

#[test]
fn retention_coalesced_publication_failures_leave_old_or_complete_new_authority() {
    for (stage, published) in [
        ("temporary sync", false),
        ("replace", false),
        ("replace", true),
        ("publication directory sync", false),
    ] {
        let dir = TempDir::new();
        let path = dir.journal();
        let base = chunk_fixture(&path);
        let original = std::fs::read(&path).unwrap();
        let mut media =
            JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
                .unwrap()
                .with_retention(1);
        let io = Rc::new(RefCell::new(RetentionIo {
            fail: Some(stage),
            publish_then_fail: published,
            ..Default::default()
        }));
        assert!(media.prune_with(io.clone()).is_err());
        let calls = &io.borrow().calls;
        assert_eq!(&calls[..4], &["temporary write"; 4]);
        let visible = std::fs::read(&path).unwrap();
        let replaced = published || stage == "publication directory sync";
        if !replaced {
            assert_eq!(visible, original);
        }
        let scan = journal::scan_overlay_reader(
            &mut std::io::Cursor::new(&visible),
            base.core(),
            base.byte_len(),
        )
        .unwrap();
        assert_eq!(scan.report.status, Status::Valid);
        assert!(!scan.report.needs_recovery());
        assert_eq!(scan.report.generations.len(), if replaced { 1 } else { 2 });
        assert_eq!(scan.report.generations.last().unwrap().id, 2);
        let image = scan.overlay.unwrap();
        for lba in 0..5000 {
            assert_eq!(image.read_sector(lba).unwrap(), media.read_sector(lba));
        }
        drop(media);
        let media =
            JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
                .unwrap();
        assert_eq!(media.read_sector(4999), [0x55; SECTOR_LEN]);
    }
}

#[test]
fn retention_coalesced_appends_retry_short_and_interrupted_writes() {
    use unemu_core_files::{FileIo, Filesystem};
    struct ShortFile(Box<dyn FileIo>, Rc<Cell<usize>>);
    impl Read for ShortFile {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.0.read(bytes)
        }
    }
    impl Seek for ShortFile {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            self.0.seek(from)
        }
    }
    impl Write for ShortFile {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let count = self.1.get();
            self.1.set(count + 1);
            if count.is_multiple_of(3) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.0.write(&bytes[..bytes.len().min(4093)])
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    impl FileIo for ShortFile {
        fn metadata(&self) -> io::Result<std::fs::Metadata> {
            self.0.metadata()
        }
        fn set_len(&mut self, size: u64) -> io::Result<()> {
            self.0.set_len(size)
        }
        fn set_permissions(&mut self, mode: std::fs::Permissions) -> io::Result<()> {
            self.0.set_permissions(mode)
        }
        fn sync_all(&mut self) -> io::Result<()> {
            self.0.sync_all()
        }
    }
    struct ShortFilesystem(Rc<Cell<usize>>);
    impl Filesystem for ShortFilesystem {
        fn create_new(
            &self,
            path: &Path,
            mode: Option<&std::fs::Permissions>,
        ) -> io::Result<Box<dyn FileIo>> {
            Ok(Box::new(ShortFile(
                unemu_core_files::HostFilesystem::new().create_new(path, mode)?,
                self.0.clone(),
            )))
        }
    }
    let dir = TempDir::new();
    let path = dir.journal();
    let base = chunk_fixture(&path);
    let mut media =
        JournalMedia::open_verified(&path, &base, base.byte_len(), SinkStatus::default())
            .unwrap()
            .with_retention(1);
    let file = media.file.clone().unwrap();
    let calls = Rc::new(Cell::new(0));
    let fs = ShortFilesystem(calls.clone());
    media
        .inner
        .prune_with(&mut |_| journal_replacement(file.borrow_mut().replace_with(&fs)))
        .unwrap();
    assert!(calls.get() > 1000);
    let scan = journal::scan_overlay_reader(
        &mut File::open(&path).unwrap(),
        base.core(),
        base.byte_len(),
    )
    .unwrap();
    assert_eq!(scan.report.status, Status::Valid);
    assert_eq!(scan.report.generations.len(), 1);
    let image = scan.overlay.unwrap();
    for lba in 0..5000 {
        assert_eq!(image.read_sector(lba).unwrap(), media.read_sector(lba));
    }
}

#[test]
fn restored_bytes_and_checkpointed_writes_still_close_the_session() {
    for checkpoint in [false, true] {
        let dir = TempDir::new();
        let path = dir.journal();
        let mut media = real_mount(&path).unwrap();
        media.write_batch(&[(0, [0x73; SECTOR_LEN])]);
        media.write_batch(&[(0, [0; SECTOR_LEN])]);
        if checkpoint {
            media.checkpoint().unwrap();
        }
        media.finish().unwrap();
        let media = real_mount(&path).unwrap();
        assert_eq!(media.read_sector(0), [0; SECTOR_LEN]);
        let generations = &media.mount_report().generations;
        assert_eq!(generations.len(), if checkpoint { 2 } else { 1 });
        assert_eq!(generations[0].commands, 2);
        assert_eq!(
            generations.last().unwrap().reason,
            ClosingReason::SessionEnd
        );
        assert_eq!(
            generations.last().unwrap().commands,
            if checkpoint { 0 } else { 2 }
        );
    }
}
