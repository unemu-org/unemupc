// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where a journal is kept: one record of the contract
//! (`unemu_core_api::Record`), core-contract.md §12.5 (move 1).
//!
//! [`crate::JournalMedia`] reads, appends, cuts, synchronizes and replaces a
//! record. Behind it may be a journal file (supplied by its host), a buffer
//! in memory, or any storage a front end hands to the core. The journal's
//! bytes and recovery rules do not depend on which.

use std::io::{self, Read, Seek, SeekFrom};
use unemu_core_api as contract;

/// The contract's error as a host error with the same text, for the scans
/// and reports that speak `io::Error`.
pub(crate) fn io_error(error: contract::Error) -> io::Error {
    io::Error::other(error.message)
}

/// Bytes read at any offset: a record or a replacement.
pub(crate) trait ReadAt {
    fn len_now(&self) -> Result<u64, contract::Error>;
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), contract::Error>;
}

impl ReadAt for dyn contract::Record + '_ {
    fn len_now(&self) -> Result<u64, contract::Error> {
        self.size()
    }
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), contract::Error> {
        self.read_at(offset, buf)
    }
}

impl ReadAt for dyn contract::Replacement + '_ {
    fn len_now(&self) -> Result<u64, contract::Error> {
        self.size()
    }
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), contract::Error> {
        self.read_at(offset, buf)
    }
}

/// `Read` and `Seek` over bytes read at any offset, for the scans that take a
/// reader. The length is taken once, when the cursor is made.
pub(crate) struct Cursor<'a, T: ReadAt + ?Sized> {
    source: &'a mut T,
    len: u64,
    position: u64,
    cache: ReadWindow,
}

impl<'a, T: ReadAt + ?Sized> Cursor<'a, T> {
    pub(crate) fn new(source: &'a mut T) -> io::Result<Self> {
        let len = source.len_now().map_err(io_error)?;
        Ok(Self {
            source,
            len,
            position: 0,
            cache: ReadWindow::default(),
        })
    }

    pub(crate) fn read_frame_at(
        &mut self,
        offset: u64,
        frame: &mut [u8; crate::FRAME_LEN],
    ) -> io::Result<()> {
        if self.len.saturating_sub(offset) < frame.len() as u64 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let cached = offset
            .checked_sub(self.cache.start)
            .and_then(|start| usize::try_from(start).ok())
            .and_then(|start| self.cache.bytes.get(start..))
            .and_then(|bytes| bytes.get(..frame.len()));
        if let Some(bytes) = cached {
            frame.copy_from_slice(bytes);
            Ok(())
        } else {
            // LBA order can scatter these offsets. Read-ahead on each miss can
            // amplify I/O by thousands; preserve the grammar scan's window and
            // position so it can resume without refilling after comparisons.
            self.source.read_exact_at(offset, frame).map_err(io_error)
        }
    }
}

impl<T: ReadAt + ?Sized> Read for Cursor<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining =
            usize::try_from(self.len.saturating_sub(self.position)).unwrap_or(usize::MAX);
        let count = bytes.len().min(remaining);
        self.cache.read(
            self.len,
            self.position,
            &mut bytes[..count],
            |offset, bytes| self.source.read_exact_at(offset, bytes).map_err(io_error),
        )?;
        self.position += count as u64;
        Ok(count)
    }
}

impl<T: ReadAt + ?Sized> Seek for Cursor<'_, T> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::Current(n) => i128::from(self.position) + i128::from(n),
            SeekFrom::End(n) => i128::from(self.len) + i128::from(n),
        };
        self.position =
            u64::try_from(position).map_err(|_| io::Error::other("invalid record seek"))?;
        Ok(self.position)
    }
}

/// Reuse positional reads across frame and header boundaries without changing
/// the source's cursor. A scan owns its window, so appends/replacements cannot
/// leave stale bytes in a later scan.
#[derive(Default)]
pub(crate) struct ReadWindow {
    start: u64,
    bytes: Vec<u8>,
}

pub(crate) const READ_CHUNK: usize = 1024 * 1024;

impl ReadWindow {
    pub(crate) fn read(
        &mut self,
        length: u64,
        mut offset: u64,
        mut output: &mut [u8],
        mut read: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        while !output.is_empty() {
            if offset < self.start || offset >= self.start + self.bytes.len() as u64 {
                let count = length.saturating_sub(offset).min(READ_CHUNK as u64) as usize;
                if count == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.bytes.resize(count, 0);
                // A failed/partial fill must never become a valid cache entry.
                self.start = u64::MAX - READ_CHUNK as u64;
                read(offset, &mut self.bytes)?;
                self.start = offset;
            }
            let start = (offset - self.start) as usize;
            let count = output.len().min(self.bytes.len() - start);
            output[..count].copy_from_slice(&self.bytes[start..start + count]);
            offset += count as u64;
            output = &mut output[count..];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ClosingReason, Frame, Header, Record, SectorSource, Status, FRAME_LEN, SECTOR_LEN,
    };
    use std::cell::Cell;

    struct Source {
        bytes: Vec<u8>,
        lengths: Cell<usize>,
        reads: Vec<(u64, usize)>,
        fail_at: Option<u64>,
    }

    impl Source {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                lengths: Cell::new(0),
                reads: Vec::new(),
                fail_at: None,
            }
        }
    }

    impl ReadAt for Source {
        fn len_now(&self) -> Result<u64, contract::Error> {
            self.lengths.set(self.lengths.get() + 1);
            Ok(self.bytes.len() as u64)
        }
        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), contract::Error> {
            self.reads.push((offset, buf.len()));
            if self.fail_at == Some(offset) {
                self.fail_at = None;
                buf[..7].fill(0xff);
                return Err(contract::Error::new(
                    contract::ErrorKind::StorageUncertain,
                    "injected partial window fill",
                ));
            }
            let start = offset as usize;
            buf.copy_from_slice(&self.bytes[start..start + buf.len()]);
            Ok(())
        }
    }

    #[test]
    fn cursor_failed_partial_fill_is_not_cached_on_retry() {
        let mut source = Source::new(vec![0x42; READ_CHUNK + 512]);
        source.fail_at = Some(READ_CHUNK as u64);
        let mut cursor = Cursor::new(&mut source).unwrap();
        let mut bytes = [0; 32];
        cursor.read_exact(&mut bytes).unwrap();
        cursor
            .seek(SeekFrom::Start(READ_CHUNK as u64 - 16))
            .unwrap();
        cursor.read_exact(&mut bytes[..16]).unwrap();
        let error = cursor.read_exact(&mut bytes).unwrap_err();
        assert_eq!(error.to_string(), "injected partial window fill");
        assert_eq!(cursor.stream_position().unwrap(), READ_CHUNK as u64);
        cursor.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, [0x42; 32]);
        assert_eq!(source.lengths.get(), 1);
        assert_eq!(
            source.reads,
            [
                (0, READ_CHUNK),
                (READ_CHUNK as u64, 512),
                (READ_CHUNK as u64, 512)
            ]
        );
    }

    #[test]
    fn cursor_rereads_prior_windows_and_spans_chunk_boundaries() {
        let bytes: Vec<_> = (0..2 * READ_CHUNK + 73)
            .map(|index| (index as u64 ^ (index as u64 >> 11)) as u8)
            .collect();
        let mut source = Source::new(bytes.clone());
        let mut cursor = Cursor::new(&mut source).unwrap();
        let mut read = [0; 64];
        cursor.read_exact(&mut read).unwrap();
        assert_eq!(read, bytes[..64]);
        cursor
            .seek(SeekFrom::Start(READ_CHUNK as u64 - 16))
            .unwrap();
        cursor.read_exact(&mut read).unwrap();
        assert_eq!(read, bytes[READ_CHUNK - 16..READ_CHUNK + 48]);
        cursor.seek(SeekFrom::Start(0)).unwrap();
        cursor.read_exact(&mut read).unwrap();
        assert_eq!(read, bytes[..64]);
        cursor.seek(SeekFrom::End(-73)).unwrap();
        let mut tail = [0; 100];
        assert_eq!(cursor.read(&mut tail).unwrap(), 73);
        assert_eq!(&tail[..73], &bytes[2 * READ_CHUNK..]);
        assert_eq!(cursor.read(&mut tail).unwrap(), 0);
        assert_eq!(source.lengths.get(), 1);
        assert_eq!(
            source.reads,
            [
                (0, READ_CHUNK),
                (READ_CHUNK as u64, READ_CHUNK),
                (0, READ_CHUNK),
                (2 * READ_CHUNK as u64, 73)
            ]
        );
    }

    #[test]
    fn retention_payload_rereads_bound_descending_lbas() {
        retention_payload_rereads(4096, |index, sectors| sectors - 1 - index);
    }

    #[test]
    fn retention_payload_rereads_bound_shuffled_lbas() {
        // An odd multiplier permutes this power-of-two range reproducibly.
        retention_payload_rereads(4096, |index, sectors| (index * 2053) % sectors);
    }

    fn retention_payload_rereads(sectors: u64, lba_at: impl Fn(u64, u64) -> u64) {
        let base = crate::VerifiedBase::zero(sectors * SECTOR_LEN as u64).unwrap();
        let mut bytes = base.identity().encode().unwrap().to_vec();
        let mut sequence = 0;
        let mut emit = |generation, record| {
            sequence += 1;
            bytes.extend_from_slice(
                &Frame {
                    sequence,
                    generation,
                    record,
                }
                .encode()
                .unwrap(),
            );
        };
        for index in 0..sectors {
            let lba = lba_at(index, sectors);
            emit(
                1,
                Record::Sector {
                    lba,
                    bytes: Box::new([lba as u8; SECTOR_LEN]),
                },
            );
            emit(1, Record::CommandEnd { sectors: 1 });
        }
        emit(
            1,
            Record::GenerationEnd {
                reason: ClosingReason::Checkpoint,
            },
        );
        emit(
            2,
            Record::GenerationEnd {
                reason: ClosingReason::SessionEnd,
            },
        );
        let length = bytes.len();
        assert!(length > 4 * READ_CHUNK);
        let mut source = Source::new(bytes);
        let mut cursor = Cursor::new(&mut source).unwrap();
        let mut scan = crate::scan::ClosedScan::new(&mut cursor, &base).unwrap();
        assert!(scan.next_generation(&mut cursor, |_| Ok(())).unwrap());
        let scan_bytes: usize = cursor.source.reads.iter().map(|(_, count)| count).sum();
        assert_eq!(
            scan_bytes, length,
            "grammar scan keeps sequential read-ahead"
        );
        let scan_reads = cursor.source.reads.len();
        let frames = crate::scan::ReaderFrames(std::cell::RefCell::new(&mut cursor));
        let mut seen = 0;
        for (expected, item) in scan.replacements(&frames).enumerate() {
            let (lba, bytes) = item.unwrap();
            assert_eq!(lba, expected as u64);
            assert_eq!(*bytes, [lba as u8; SECTOR_LEN]);
            seen += 1;
        }
        assert_eq!(seen, sectors);
        let reread_bytes: usize = cursor.source.reads[scan_reads..]
            .iter()
            .map(|(_, count)| count)
            .sum();
        eprintln!(
            "retention payload rereads: sectors={sectors} bytes={reread_bytes} bound={}",
            sectors as usize * FRAME_LEN
        );
        assert!(
            reread_bytes <= sectors as usize * FRAME_LEN,
            "payload rereads use at most one frame per sector: {reread_bytes}"
        );
        assert!(cursor.source.reads[scan_reads..]
            .iter()
            .all(|(_, count)| *count <= FRAME_LEN));
        let payload_reads = cursor.source.reads.len();
        assert!(scan.next_generation(&mut cursor, |_| Ok(())).unwrap());
        assert!(!scan.next_generation(&mut cursor, |_| Ok(())).unwrap());
        assert_eq!(
            cursor.source.reads.len(),
            payload_reads,
            "payload reads preserve the scan window"
        );
        assert_eq!(scan.report.generations.len(), 2);
    }

    #[test]
    fn retention_frame_read_failure_preserves_scan_window_and_position() {
        use crate::FrameSource;
        let offset = READ_CHUNK as u64 + 64;
        let mut source = Source::new(vec![0x42; 2 * READ_CHUNK]);
        source.fail_at = Some(offset);
        let mut cursor = Cursor::new(&mut source).unwrap();
        let mut prefix = [0; 16];
        cursor.read_exact(&mut prefix).unwrap();
        let mut frame = [0; FRAME_LEN];
        let frames = crate::scan::ReaderFrames(std::cell::RefCell::new(&mut cursor));
        assert_eq!(
            frames
                .read_frame(offset, &mut frame)
                .unwrap_err()
                .to_string(),
            "injected partial window fill"
        );
        frames.read_frame(offset, &mut frame).unwrap();
        assert_eq!(frame, [0x42; FRAME_LEN]);
        frames.read_frame(32, &mut frame).unwrap();
        assert_eq!(frame, [0x42; FRAME_LEN]);
        assert_eq!(
            frames
                .read_frame((2 * READ_CHUNK - FRAME_LEN + 1) as u64, &mut frame)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(cursor.stream_position().unwrap(), 16);
        cursor.read_exact(&mut prefix).unwrap();
        assert_eq!(prefix, [0x42; 16]);
        assert_eq!(
            cursor.source.reads,
            [(0, READ_CHUNK), (offset, FRAME_LEN), (offset, FRAME_LEN)]
        );
    }

    #[test]
    fn cursor_incomplete_last_frame_is_recoverable_but_refused_for_retention() {
        let base = crate::VerifiedBase::zero(SECTOR_LEN as u64).unwrap();
        let mut bytes = Header::new(&[0; SECTOR_LEN], 0)
            .unwrap()
            .encode()
            .unwrap()
            .to_vec();
        let mut sequence = 0;
        let mut emit = |generation, record| {
            sequence += 1;
            bytes.extend_from_slice(
                &Frame {
                    sequence,
                    generation,
                    record,
                }
                .encode()
                .unwrap(),
            );
        };
        // Force frame reads across the cursor's first chunk boundary.
        for _ in 0..READ_CHUNK / FRAME_LEN {
            emit(
                1,
                Record::Sector {
                    lba: 0,
                    bytes: Box::new([0x42; SECTOR_LEN]),
                },
            );
            emit(1, Record::CommandEnd { sectors: 1 });
        }
        emit(
            1,
            Record::GenerationEnd {
                reason: ClosingReason::Checkpoint,
            },
        );
        emit(
            2,
            Record::Sector {
                lba: 0,
                bytes: Box::new([0x91; SECTOR_LEN]),
            },
        );
        bytes.pop();
        let mut source = Source::new(bytes);
        let mut cursor = Cursor::new(&mut source).unwrap();
        let mut scan = crate::scan::ClosedScan::new(&mut cursor, &base).unwrap();
        assert!(scan.next_generation(&mut cursor, |_| Ok(())).unwrap());
        assert_eq!(
            scan.next_generation(&mut cursor, |_| Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let recovered = crate::scan_overlay_reader(&mut cursor, &base, base.byte_len()).unwrap();
        assert!(matches!(recovered.report.status, Status::TornTail(_)));
        assert_eq!(recovered.report.discarded_bytes, FRAME_LEN - 1);
        assert_eq!(
            recovered.overlay.unwrap().read_sector(0).unwrap(),
            [0x42; SECTOR_LEN]
        );
        assert_eq!(source.lengths.get(), 1);
    }
}
