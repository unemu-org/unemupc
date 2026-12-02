// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only ATAPI CD-ROM, PIO packet transport and cooked CD sectors.
//!
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.
//!
//! | Standard section | Modelled | Omitted / approximation |
//! | --- | --- | --- |
//! | ATA/ATAPI-4, T13/1153D rev. 17, §7 Device register descriptions, §8 Command descriptions (PACKET, IDENTIFY PACKET DEVICE, DEVICE RESET, EXECUTE DEVICE DIAGNOSTIC), §9 Protocol | ATAPI signature, 12-byte packets, CoD/IO interrupt reason, byte-count limited PIO blocks, nIEN, SRST, status acknowledgement | Immediate service; no DMA, overlap, queued commands, electrical timing or slave device |
//! | SFF-8020i rev. 2.6, Command Packet Descriptions: INQUIRY, REQUEST SENSE, TEST UNIT READY, START/STOP UNIT, PREVENT/ALLOW MEDIUM REMOVAL, READ CAPACITY, READ(10), READ(12), READ TOC, MODE SENSE, SEEK | Detection, cooked 2048-byte reads, LBA/MSF TOC, mode pages, tray lock, fixed sense and unit attention | No writes, CD audio, raw sectors, subchannels or deliberate media errors |
//! | SCSI-2, §7.2 Sense data, §8 All device types, §14 CD-ROM devices; MMC, Command descriptions: READ TOC/PMA/ATIP and MODE SENSE | CHECK CONDITION via ATA ERR and sense-key nibble, ILLEGAL REQUEST for unsupported requests, NOT READY without media | One data session; no recording or audio commands |
//!
//! Media is independent of packet transport: a track list and a cooked-sector
//! read operation leave room for other image formats without changing the PIO
//! state machine. Bases have a verified SHA-256 identity and are never writable.

use device::{
    AccessDir, Device, DeviceError, NextEvent, TraceBuffer, TraceEvent, TracePolicy, VClock,
};

const READY: u8 = 0x40;
const DRQ: u8 = 8;
const ERR: u8 = 1;
const SECTOR: usize = 2048;

/// One track's immutable layout. MMC, READ TOC/PMA/ATIP, TOC data format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdTrack {
    pub number: u8,
    pub start_lba: u32,
    /// MMC control/ADR byte: 14h for a data track with position information.
    pub control_adr: u8,
}

/// Read-only CD medium. SFF-8020i, READ(10)/READ(12) and READ TOC;
/// `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.
///
/// Every sector access passes through this seam. A later image implementation
/// can resolve raw sectors and sector errors here without changing transport.
pub trait CdMedia {
    fn sha256(&self) -> [u8; 32];
    fn name(&self) -> &str;
    fn sector_count(&self) -> u32;
    fn tracks(&self) -> &[CdTrack];
    fn read_cooked(&self, lba: u32) -> Result<[u8; SECTOR], CdReadError>;
}

/// A failed cooked-sector read, translated to SCSI sense by the packet layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdReadError {
    OutOfRange,
    Unreadable,
}

/// A host operation refused at the current packet boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CdChangeError {
    #[error("CD-ROM transfer is active")]
    Busy,
    #[error("CD-ROM tray is locked")]
    Locked,
    #[error("unknown CD medium")]
    UnknownMedium,
}

#[derive(Clone, Default)]
struct State {
    regs: [u8; 8],
    control: u8,
    irq: bool,
    phase: u8,
    packet: [u8; 12],
    packet_len: usize,
    limit: usize,
    buffer: Vec<u8>,
    cursor: usize,
    response: Vec<u8>,
    response_cursor: usize,
    read_lba: u32,
    read_left: u32,
    read_offset: usize,
    sense: [u8; 3],
    attention: bool,
    locked: bool,
    inserted: Option<usize>,
    tray: Option<usize>,
}

/// Secondary-master CD-ROM behind the device seam. ATA/ATAPI-4, §9 packet
/// protocols; `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.
pub struct Atapi {
    base: u16,
    control_port: u16,
    media: Vec<Box<dyn CdMedia>>,
    state: State,
    /// Latest bus time seen, for trace timestamps only.
    now: VClock,
    /// Run-scoped access record; not part of hardware snapshots.
    trace: TraceBuffer,
}

impl Atapi {
    pub fn new(
        base: u16,
        control_port: u16,
        media: Vec<Box<dyn CdMedia>>,
        inserted: Option<usize>,
    ) -> Result<Self, CdChangeError> {
        if inserted.is_some_and(|i| i >= media.len()) {
            return Err(CdChangeError::UnknownMedium);
        }
        let mut drive = Self {
            base,
            control_port,
            media,
            state: State {
                inserted,
                tray: inserted,
                ..State::default()
            },
            now: VClock::default(),
            trace: TraceBuffer::default(),
        };
        drive.reset_state();
        Ok(drive)
    }

    pub fn catalogue(&self) -> impl Iterator<Item = &dyn CdMedia> {
        self.media.iter().map(Box::as_ref)
    }

    pub fn inserted(&self) -> Option<usize> {
        self.state.inserted
    }
    pub fn activity(&self) -> bool {
        self.state.phase != 0
    }
    pub fn check_boundary(&self) -> Result<(), CdChangeError> {
        if self.activity() {
            Err(CdChangeError::Busy)
        } else {
            Ok(())
        }
    }
    pub fn add_medium(&mut self, media: Box<dyn CdMedia>) -> Result<usize, CdChangeError> {
        self.check_boundary()?;
        let index = self.media.len();
        self.media.push(media);
        Ok(index)
    }
    pub fn change_medium(&mut self, index: Option<usize>) -> Result<(), CdChangeError> {
        self.check_boundary()?;
        if self.state.locked {
            return Err(CdChangeError::Locked);
        }
        if index.is_some_and(|i| i >= self.media.len()) {
            return Err(CdChangeError::UnknownMedium);
        }
        if self.state.inserted != index || self.state.tray != index {
            self.state.inserted = index;
            self.state.tray = index;
            self.state.attention = true;
        }
        Ok(())
    }
    fn medium(&self) -> Option<&dyn CdMedia> {
        self.state
            .inserted
            .and_then(|i| self.media.get(i))
            .map(Box::as_ref)
    }
    /// ATA/ATAPI-4 §9.1: signatures also identify an aborted ATA probe.
    fn signature(&mut self) {
        self.state.regs[2..7].copy_from_slice(&[1, 1, 0x14, 0xEB, 0]);
    }
    /// ATA/ATAPI-4 §7.15.6.2 and §9.4: reset leaves PACKET DRDY clear.
    fn reset_state(&mut self) {
        self.state = State {
            control: self.state.control,
            inserted: self.state.inserted,
            tray: self.state.tray,
            attention: self.state.attention,
            ..State::default()
        };
        self.state.regs[1] = 1;
        self.signature();
    }
    fn complete(&mut self) {
        let s = &mut self.state;
        s.phase = 0;
        s.regs[7] = READY;
        s.regs[2] = 3;
        s.regs[4] = 0;
        s.regs[5] = 0;
        s.irq = true;
    }
    fn check(&mut self, key: u8, asc: u8, ascq: u8) {
        self.complete();
        self.state.sense = [key, asc, ascq];
        self.state.regs[1] = (key << 4) | 4;
        self.state.regs[7] |= ERR;
    }
    fn command(&mut self, command: u8) {
        if self.state.control & 4 != 0 {
            return;
        }
        let s = &mut self.state;
        s.irq = false;
        s.phase = 0;
        s.buffer.clear();
        s.response.clear();
        s.cursor = 0;
        s.response_cursor = 0;
        s.read_left = 0;
        s.read_offset = 0;
        s.regs[1] = 0;
        s.regs[7] = READY;
        match command {
            0x08 | 0x90 => {
                self.reset_state();
                self.state.irq = command == 0x90;
            }
            0xA1 => {
                let mut data = vec![0; 512];
                data[..2].copy_from_slice(&0x8580u16.to_le_bytes());
                for (word, len, text) in [
                    (10, 20, "UNEMUCD00000000000001"),
                    (23, 8, "1.0"),
                    (27, 40, "UNEMU ATAPI CD-ROM"),
                ] {
                    for i in 0..len {
                        data[word * 2 + (i ^ 1)] = text.as_bytes().get(i).copied().unwrap_or(b' ');
                    }
                }
                data[98..100].copy_from_slice(&0x0200u16.to_le_bytes());
                data[160..162].copy_from_slice(&0x0010u16.to_le_bytes());
                s.buffer = data;
                s.phase = 3;
                s.regs[7] |= DRQ;
                s.irq = true;
            }
            0xA0 => {
                s.limit = usize::from(u16::from_le_bytes([s.regs[4], s.regs[5]]));
                s.packet_len = 0;
                s.phase = 1;
                s.regs[2] = 1;
                s.regs[7] |= DRQ;
            }
            0xEF if s.regs[0] == 3 && matches!(s.regs[2], 0 | 1 | 8..=12) => self.complete(),
            _ => {
                self.check(5, 0x20, 0);
                if matches!(command, 0xEC | 0x20) {
                    self.signature();
                }
            }
        }
    }
    fn response(&mut self, mut bytes: Vec<u8>, allocation: usize) {
        bytes.truncate(allocation);
        if !self.valid_transfer(bytes.len() as u64) {
            return;
        }
        self.state.response = bytes;
        self.block();
    }
    /// ATA/ATAPI-4 §8.21.4: odd limits only fit a final block; no-data
    /// commands ignore the count. Validation needs the CDB's actual data length.
    fn valid_transfer(&mut self, length: u64) -> bool {
        let limit = self.state.limit.min(65534);
        if length != 0 && (limit == 0 || (limit & 1 != 0 && length > limit as u64)) {
            self.check(5, 0x24, 0);
            return false;
        }
        self.state.limit = limit;
        true
    }
    fn block(&mut self) {
        let s = &mut self.state;
        s.buffer.clear();
        s.cursor = 0;
        if s.read_left == 0 {
            let end = (s.response_cursor + s.limit).min(s.response.len());
            s.buffer
                .extend_from_slice(&s.response[s.response_cursor..end]);
            s.response_cursor = end;
        } else {
            while s.buffer.len() < s.limit && s.read_left != 0 {
                let Some(medium) = s.inserted.and_then(|i| self.media.get(i)) else {
                    self.check(2, 0x3A, 0);
                    return;
                };
                let sector = match medium.read_cooked(s.read_lba) {
                    Ok(sector) => sector,
                    Err(CdReadError::OutOfRange) => {
                        self.check(5, 0x21, 0);
                        return;
                    }
                    Err(CdReadError::Unreadable) => {
                        self.check(3, 0x11, 0);
                        return;
                    }
                };
                let count = (s.limit - s.buffer.len()).min(SECTOR - s.read_offset);
                s.buffer
                    .extend_from_slice(&sector[s.read_offset..s.read_offset + count]);
                s.read_offset += count;
                if s.read_offset == SECTOR {
                    s.read_offset = 0;
                    s.read_lba += 1;
                    s.read_left -= 1;
                }
            }
        }
        if s.buffer.is_empty() {
            self.complete();
        } else {
            s.phase = 2;
            s.regs[2] = 2;
            let count = (s.buffer.len() as u16).to_le_bytes();
            s.regs[4] = count[0];
            s.regs[5] = count[1];
            s.regs[7] = READY | DRQ;
            s.irq = true;
        }
    }
    fn packet(&mut self) {
        // ATA/ATAPI-4 §8.21.6 requires the complete CDB even for rejected DMA.
        if self.state.regs[0] & 3 != 0 {
            self.check(5, 0x20, 0);
            return;
        }
        let p = self.state.packet;
        let be16 = |i| usize::from(u16::from_be_bytes([p[i], p[i + 1]]));
        let be32 = |i| u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
        if !matches!(
            p[0],
            0x00 | 0x03 | 0x12 | 0x1B | 0x1E | 0x25 | 0x28 | 0xA8 | 0x2B | 0x43 | 0x1A | 0x5A
        ) {
            self.check(5, 0x20, 0);
            return;
        }
        if !matches!(p[0], 0x03 | 0x12) {
            if self.medium().is_none() && !matches!(p[0], 0x1B | 0x1E | 0x5A | 0x1A) {
                self.check(2, 0x3A, 0);
                return;
            }
            if self.state.attention {
                self.state.attention = false;
                self.check(6, 0x28, 0);
                return;
            }
        }
        match p[0] {
            0x00 => self.complete(),
            0x03 => {
                let [key, asc, ascq] = self.state.sense;
                let mut data = vec![0; 18];
                data[0] = 0x70;
                data[2] = key;
                data[7] = 10;
                data[12] = asc;
                data[13] = ascq;
                self.state.sense = [0; 3];
                self.response(data, usize::from(p[4]));
            }
            0x12 if p[1] == 0 && p[2] == 0 => {
                let mut data = vec![0; 36];
                data[..5].copy_from_slice(&[5, 0x80, 0, 0x21, 31]);
                data[8..16].copy_from_slice(b"UNEMU   ");
                data[16..32].copy_from_slice(b"ATAPI CD-ROM    ");
                data[32..36].copy_from_slice(b"1.0 ");
                self.response(data, usize::from(p[4]));
            }
            0x1B => {
                if p[4] & 2 != 0 {
                    if self.state.locked {
                        self.check(5, 0x53, 2);
                        return;
                    }
                    let inserted = if p[4] & 1 == 0 { None } else { self.state.tray };
                    if self.state.inserted != inserted {
                        self.state.inserted = inserted;
                        self.state.attention = true;
                    }
                }
                self.complete();
            }
            0x1E if p[4] & !1 == 0 => {
                self.state.locked = p[4] & 1 != 0;
                self.complete();
            }
            0x25 => {
                let count = self.medium().map_or(0, CdMedia::sector_count);
                let mut data = count.saturating_sub(1).to_be_bytes().to_vec();
                data.extend_from_slice(&(SECTOR as u32).to_be_bytes());
                self.response(data, 8);
            }
            0x28 | 0xA8 => {
                let lba = be32(2);
                let count = if p[0] == 0x28 {
                    be16(7) as u32
                } else {
                    be32(6)
                };
                if lba
                    .checked_add(count)
                    .is_none_or(|end| end > self.medium().map_or(0, CdMedia::sector_count))
                {
                    self.check(5, 0x21, 0);
                    return;
                }
                if !self.valid_transfer(u64::from(count) * SECTOR as u64) {
                    return;
                }
                self.state.read_lba = lba;
                self.state.read_left = count;
                self.block();
            }
            0x2B => {
                if be32(2) >= self.medium().map_or(0, CdMedia::sector_count) {
                    self.check(5, 0x21, 0);
                } else {
                    self.complete();
                }
            }
            0x43 => self.toc(
                p[1] & 2 != 0,
                if p[2] & 15 != 0 { p[2] & 15 } else { p[9] >> 6 },
                p[6],
                be16(7),
            ),
            0x1A | 0x5A => self.mode_sense(
                p[0] == 0x5A,
                p[2],
                p[3],
                if p[0] == 0x5A {
                    be16(7)
                } else {
                    usize::from(p[4])
                },
            ),
            _ => self.check(5, 0x20, 0),
        }
    }
    fn toc(&mut self, msf: bool, format: u8, start: u8, allocation: usize) {
        let Some(medium) = self.medium() else {
            self.check(2, 0x3A, 0);
            return;
        };
        if format > 1 || (start > medium.tracks().last().map_or(1, |t| t.number) && start != 0xAA) {
            self.check(5, 0x24, 0);
            return;
        }
        let tracks = medium.tracks();
        let first = tracks.first().map_or(1, |t| t.number);
        let last = tracks.last().map_or(first, |t| t.number);
        let mut data = vec![
            0,
            0,
            if format == 1 { 1 } else { first },
            if format == 1 { 1 } else { last },
        ];
        let entries: Vec<_> = if format == 1 {
            tracks.first().copied().into_iter().collect()
        } else {
            tracks
                .iter()
                .copied()
                .filter(|t| t.number >= start)
                .chain(std::iter::once(CdTrack {
                    number: 0xAA,
                    start_lba: medium.sector_count(),
                    control_adr: 0x14,
                }))
                .collect()
        };
        for track in entries {
            data.extend_from_slice(&[0, track.control_adr, track.number, 0]);
            if msf {
                let frames = u64::from(track.start_lba) + 150;
                data.extend_from_slice(&[
                    0,
                    (frames / (60 * 75)) as u8,
                    (frames / 75 % 60) as u8,
                    (frames % 75) as u8,
                ]);
            } else {
                data.extend_from_slice(&track.start_lba.to_be_bytes());
            }
        }
        let len = (data.len() as u16 - 2).to_be_bytes();
        data[..2].copy_from_slice(&len);
        self.response(data, allocation);
    }
    fn mode_sense(&mut self, ten: bool, page: u8, subpage: u8, allocation: usize) {
        if subpage != 0 || page >> 6 == 3 {
            self.check(5, 0x24, 0);
            return;
        }
        let code = page & 0x3F;
        let mut data = vec![0; if ten { 8 } else { 4 }];
        let mut found = false;
        for (number, payload) in [
            (1, vec![0, 0, 0, 0, 0, 0]),
            (0x0D, vec![0, 1, 0, 60, 0, 75]),
            (0x0E, vec![0; 14]),
            (
                0x2A,
                vec![
                    0, 0, 0, 0, 0x29, 0, 2, 0xC2, 0, 2, 0, 0, 2, 0xC2, 0, 0, 0, 0,
                ],
            ),
        ] {
            if code == number || code == 0x3F {
                found = true;
                data.extend_from_slice(&[number, payload.len() as u8]);
                if page >> 6 == 1 {
                    data.resize(data.len() + payload.len(), 0);
                } else {
                    data.extend_from_slice(&payload);
                }
            }
        }
        if !found {
            self.check(5, 0x24, 0);
            return;
        }
        if ten {
            let len = (data.len() as u16 - 2).to_be_bytes();
            data[..2].copy_from_slice(&len);
            data[3] = 0x80;
        } else {
            data[0] = data.len() as u8 - 1;
            data[2] = 0x80;
        }
        self.response(data, allocation);
    }
    fn data(&mut self, write: Option<u16>) -> u16 {
        let s = &mut self.state;
        if s.control & 4 != 0 || s.regs[7] & DRQ == 0 {
            return 0xFFFF;
        }
        if s.phase == 1 {
            if let Some(word) = write {
                s.packet[s.packet_len..s.packet_len + 2].copy_from_slice(&word.to_le_bytes());
                s.packet_len += 2;
                if s.packet_len == 12 {
                    self.packet();
                }
            }
            return 0xFFFF;
        }
        if write.is_some() || !matches!(s.phase, 2 | 3) {
            return 0xFFFF;
        }
        let word = u16::from_le_bytes([
            s.buffer[s.cursor],
            s.buffer.get(s.cursor + 1).copied().unwrap_or(0),
        ]);
        s.cursor += 2;
        if s.cursor >= s.buffer.len() {
            if s.phase == 3 {
                self.complete();
                self.state.irq = false;
            } else {
                self.block();
            }
        }
        word
    }
    fn offset(&self, port: u16, size: u8) -> Result<usize, DeviceError> {
        let offset = if port == self.control_port {
            Some(8)
        } else {
            port.checked_sub(self.base).filter(|o| *o < 8)
        };
        match offset {
            Some(0) if size == 2 => Ok(0),
            Some(o) if o != 0 && size == 1 => Ok(usize::from(o)),
            _ => Err(DeviceError::UnmappedRegister {
                kind: "port",
                offset: u64::from(port),
            }),
        }
    }
    fn read_register(&mut self, port: u16, size: u8) -> Result<u32, DeviceError> {
        let offset = self.offset(port, size)?;
        if self.state.regs[6] & 0x10 != 0 && matches!(offset, 0 | 7 | 8) {
            return Ok(if offset == 0 { 0xFFFF } else { 0 });
        }
        Ok(if offset == 0 {
            u32::from(self.data(None))
        } else {
            if offset == 7 {
                self.state.irq = false;
            }
            u32::from(self.state.regs[if offset == 8 { 7 } else { offset }])
        })
    }
    fn write_register(&mut self, port: u16, size: u8, value: u32) -> Result<(), DeviceError> {
        let offset = self.offset(port, size)?;
        let byte = value as u8;
        match offset {
            8 => {
                let old = self.state.control;
                self.state.control = byte & 6;
                if byte & 4 != 0 {
                    self.state.phase = 0;
                    self.state.regs[7] = 0x80;
                    self.state.irq = false;
                } else if old & 4 != 0 {
                    self.reset_state();
                    self.state.control = byte & 6;
                }
            }
            _ if self.state.control & 4 != 0 => {}
            6 => self.state.regs[6] = byte,
            7 if byte == 0x90 || self.state.regs[6] & 0x10 == 0 => self.command(byte),
            7 => {}
            0 if self.state.regs[6] & 0x10 == 0 => {
                self.data(Some(value as u16));
            }
            0 => {}
            1 => self.state.regs[0] = byte,
            _ => self.state.regs[offset] = byte,
        }
        Ok(())
    }
    fn trace_port(&mut self, port: u16, size: u8, dir: AccessDir, value: u32) {
        self.trace.push(TraceEvent::Port {
            at: self.now,
            port,
            size,
            dir,
            value,
        });
    }
}

impl Device for Atapi {
    fn name(&self) -> &'static str {
        "atapi"
    }
    fn port_read(&mut self, port: u16, size: u8) -> Result<u32, DeviceError> {
        let value = self.read_register(port, size)?;
        self.trace_port(port, size, AccessDir::Read, value);
        Ok(value)
    }
    fn port_write(&mut self, port: u16, size: u8, value: u32) -> Result<(), DeviceError> {
        self.write_register(port, size, value)?;
        self.trace_port(port, size, AccessDir::Write, value);
        Ok(())
    }
    fn set_trace_policy(&mut self, policy: TracePolicy) {
        self.trace.set_policy(policy);
    }
    fn trace_dropped(&self) -> u64 {
        self.trace.dropped()
    }
    fn take_trace(&mut self) -> Vec<TraceEvent> {
        self.trace.take()
    }
    fn mmio_read(&mut self, addr: u64, _: u8) -> Result<u64, DeviceError> {
        Err(DeviceError::UnmappedRegister {
            kind: "mmio",
            offset: addr,
        })
    }
    fn mmio_write(&mut self, addr: u64, _: u8, _: u64) -> Result<(), DeviceError> {
        Err(DeviceError::UnmappedRegister {
            kind: "mmio",
            offset: addr,
        })
    }
    fn tick(&mut self, now: VClock) {
        self.now = self.now.max(now);
    }
    fn next_event(&self, _: VClock) -> NextEvent {
        NextEvent::Dormant
    }
    fn irq_pending(&self) -> bool {
        self.state.irq && self.state.control & 6 == 0 && self.state.regs[6] & 0x10 == 0
    }
    fn reset(&mut self) {
        self.state.control = 0;
        self.reset_state();
    }
    fn save(&self) -> Vec<u8> {
        let s = &self.state;
        let mut bytes = vec![2];
        bytes.extend_from_slice(&self.base.to_le_bytes());
        bytes.extend_from_slice(&self.control_port.to_le_bytes());
        bytes.extend_from_slice(&s.regs);
        bytes.extend_from_slice(&[
            s.control,
            u8::from(s.irq),
            s.phase,
            u8::from(s.attention),
            u8::from(s.locked),
        ]);
        bytes.extend_from_slice(&s.sense);
        bytes.extend_from_slice(&s.packet);
        for value in [
            s.packet_len,
            s.limit,
            s.cursor,
            s.response_cursor,
            s.read_offset,
        ] {
            bytes.extend_from_slice(&(value as u64).to_le_bytes());
        }
        bytes.extend_from_slice(&s.inserted.map_or(u64::MAX, |i| i as u64).to_le_bytes());
        bytes.extend_from_slice(&s.tray.map_or(u64::MAX, |i| i as u64).to_le_bytes());
        bytes.extend_from_slice(&s.read_lba.to_le_bytes());
        bytes.extend_from_slice(&s.read_left.to_le_bytes());
        bytes.extend_from_slice(
            &s.tray
                .and_then(|i| self.media.get(i))
                .map_or([0; 32], |m| m.sha256()),
        );
        for buffer in [&s.buffer, &s.response] {
            bytes.extend_from_slice(&(buffer.len() as u32).to_le_bytes());
            bytes.extend_from_slice(buffer);
        }
        bytes
    }
    fn restore(&mut self, snapshot: &[u8]) -> Result<(), DeviceError> {
        let bad = || DeviceError::InvalidSnapshot {
            device: "atapi",
            reason: "invalid packet state or different medium",
        };
        let mut bytes = snapshot.iter().copied();
        let mut take = |n: usize| -> Result<Vec<u8>, DeviceError> {
            let part: Vec<_> = bytes.by_ref().take(n).collect();
            if part.len() == n {
                Ok(part)
            } else {
                Err(bad())
            }
        };
        if take(5)?
            != [
                vec![2],
                self.base.to_le_bytes().to_vec(),
                self.control_port.to_le_bytes().to_vec(),
            ]
            .concat()
        {
            return Err(bad());
        }
        let mut s = State::default();
        s.regs.copy_from_slice(&take(8)?);
        let flags = take(5)?;
        if flags[0] & !6 != 0 || flags[1] > 1 || flags[2] > 3 || flags[3] > 1 || flags[4] > 1 {
            return Err(bad());
        }
        s.control = flags[0];
        s.irq = flags[1] != 0;
        s.phase = flags[2];
        s.attention = flags[3] != 0;
        s.locked = flags[4] != 0;
        s.sense.copy_from_slice(&take(3)?);
        s.packet.copy_from_slice(&take(12)?);
        let mut values = [0; 6];
        for v in &mut values {
            let part = take(8)?;
            *v = u64::from_le_bytes(std::array::from_fn(|i| part[i]));
        }
        s.packet_len = usize::try_from(values[0]).map_err(|_| bad())?;
        s.limit = usize::try_from(values[1]).map_err(|_| bad())?;
        s.cursor = usize::try_from(values[2]).map_err(|_| bad())?;
        s.response_cursor = usize::try_from(values[3]).map_err(|_| bad())?;
        s.read_offset = usize::try_from(values[4]).map_err(|_| bad())?;
        s.inserted = if values[5] == u64::MAX {
            None
        } else {
            Some(usize::try_from(values[5]).map_err(|_| bad())?)
        };
        let part = take(8)?;
        let tray = u64::from_le_bytes(std::array::from_fn(|i| part[i]));
        s.tray = if tray == u64::MAX {
            None
        } else {
            Some(usize::try_from(tray).map_err(|_| bad())?)
        };
        if s.tray != self.state.tray {
            return Err(bad());
        }
        let part = take(4)?;
        s.read_lba = u32::from_le_bytes(std::array::from_fn(|i| part[i]));
        let part = take(4)?;
        s.read_left = u32::from_le_bytes(std::array::from_fn(|i| part[i]));
        if s.inserted != self.state.inserted
            || take(32)?
                != s.tray
                    .and_then(|i| self.media.get(i))
                    .map_or([0; 32], |m| m.sha256())
        {
            return Err(bad());
        }
        for buffer in [&mut s.buffer, &mut s.response] {
            let part = take(4)?;
            let len = u32::from_le_bytes(std::array::from_fn(|i| part[i])) as usize;
            if len > 65534 {
                return Err(bad());
            }
            *buffer = take(len)?;
        }
        if bytes.next().is_some()
            || s.packet_len > 12
            || s.packet_len % 2 != 0
            || s.limit > 65535
            || (s.phase == 2 && (s.limit == 0 || s.limit > 65534))
            || s.cursor % 2 != 0
            || s.cursor > s.buffer.len().next_multiple_of(2)
            || s.response_cursor > s.response.len()
            || s.read_offset >= SECTOR
            || (s.phase == 1 && s.packet_len >= 12)
            || (matches!(s.phase, 2 | 3) && (s.buffer.is_empty() || s.cursor >= s.buffer.len()))
            || (s.phase != 0 && s.regs[7] & DRQ == 0)
            || (s.read_left > 0
                && s.read_lba
                    .checked_add(s.read_left)
                    .is_none_or(|end| end > self.medium().map_or(0, CdMedia::sector_count)))
        {
            return Err(bad());
        }
        self.state = s;
        Ok(())
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use testkit::MockBus;
    struct Medium;
    impl CdMedia for Medium {
        fn sha256(&self) -> [u8; 32] {
            [0xA5; 32]
        }
        fn name(&self) -> &str {
            "test.iso"
        }
        fn sector_count(&self) -> u32 {
            4
        }
        fn tracks(&self) -> &[CdTrack] {
            &[CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x14,
            }]
        }
        fn read_cooked(&self, lba: u32) -> Result<[u8; 2048], CdReadError> {
            if lba >= 4 {
                Err(CdReadError::OutOfRange)
            } else {
                Ok(std::array::from_fn(|i| (i as u8).wrapping_add(lba as u8)))
            }
        }
    }
    fn bus() -> MockBus {
        MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(Medium)], Some(0)).unwrap(),
        ))
    }
    fn put(bus: &mut MockBus, offset: u16, value: u8) {
        bus.port_write(0x170 + offset, 1, u32::from(value)).unwrap();
    }
    fn get(bus: &mut MockBus, offset: u16) -> u8 {
        bus.port_read(0x170 + offset, 1).unwrap() as u8
    }
    fn packet(bus: &mut MockBus, cdb: &[u8], limit: u16) {
        let mut p = [0; 12];
        p[..cdb.len()].copy_from_slice(cdb);
        put(bus, 4, limit as u8);
        put(bus, 5, (limit >> 8) as u8);
        put(bus, 7, 0xA0);
        assert_eq!(get(bus, 2) & 3, 1);
        assert_eq!(get(bus, 7), READY | DRQ);
        assert!(!bus.device().irq_pending());
        assert_eq!([get(bus, 4), get(bus, 5)], limit.to_le_bytes());
        for (index, word) in p.as_chunks::<2>().0.iter().enumerate() {
            bus.port_write(0x170, 2, u32::from(u16::from_le_bytes([word[0], word[1]])))
                .unwrap();
            if index < 5 {
                assert_eq!(get(bus, 2), 1);
                assert_eq!(get(bus, 7), READY | DRQ);
                assert!(!bus.device().irq_pending());
            }
        }
    }
    fn response(bus: &mut MockBus) -> Vec<u8> {
        let mut data = Vec::new();
        while get(bus, 7) & DRQ != 0 {
            assert_eq!(get(bus, 2), 2);
            let len = usize::from(u16::from_le_bytes([get(bus, 4), get(bus, 5)]));
            assert!(len != 0);
            let mut block = Vec::new();
            for _ in 0..len.div_ceil(2) {
                block.extend_from_slice(&(bus.port_read(0x170, 2).unwrap() as u16).to_le_bytes());
            }
            block.truncate(len);
            data.extend(block);
            assert!(bus.device().irq_pending());
        }
        assert_eq!(get(bus, 2), 3);
        data
    }
    fn cd(bus: &mut MockBus) -> &mut Atapi {
        bus.device_mut()
            .as_any_mut()
            .unwrap()
            .downcast_mut()
            .unwrap()
    }
    fn sense(bus: &mut MockBus, expected: [u8; 3]) {
        assert_eq!(get(bus, 7), READY | ERR);
        assert_eq!(get(bus, 1) >> 4, expected[0]);
        packet(bus, &[3, 0, 0, 0, 18], 65534);
        let data = response(bus);
        assert_eq!([data[2], data[12], data[13]], expected);
        assert_eq!(data[0], 0x70);
    }
    #[test]
    fn review_aborted_ata_commands_restore_full_signature() {
        for command in [0xEC, 0x20] {
            let mut b = bus();
            for (reg, value) in [(2, 0x42), (3, 0x53), (4, 0x64), (5, 0x75), (6, 0xEF)] {
                put(&mut b, reg, value);
            }
            put(&mut b, 7, command);
            assert_eq!(get(&mut b, 7), READY | ERR);
            assert_ne!(get(&mut b, 1) & 4, 0);
            assert_eq!(
                [
                    get(&mut b, 2),
                    get(&mut b, 3),
                    get(&mut b, 4),
                    get(&mut b, 5),
                    get(&mut b, 6)
                ],
                [1, 1, 0x14, 0xEB, 0]
            );
        }
    }

    #[test]
    fn review_command_resets_preserve_host_interrupt_mask() {
        for command in [8, 0x90] {
            let mut b = bus();
            b.port_write(0x376, 1, 2).unwrap();
            put(&mut b, 7, command);
            assert!(!b.device().irq_pending());
            put(&mut b, 7, 0xA1);
            assert!(!b.device().irq_pending());
            b.port_write(0x376, 1, 0).unwrap();
            assert!(b.device().irq_pending());
        }
    }

    #[test]
    fn review_packet_device_resets_clear_drdy() {
        for reset in 0..5 {
            let mut b = bus();
            if reset != 0 {
                packet(&mut b, &[0], 2048);
                assert_eq!(get(&mut b, 7), READY);
            }
            match reset {
                1 => {
                    b.port_write(0x376, 1, 4).unwrap();
                    b.port_write(0x376, 1, 0).unwrap();
                }
                2 => put(&mut b, 7, 8),
                3 => put(&mut b, 7, 0x90),
                4 => b.device_mut().reset(),
                _ => {}
            }
            assert_eq!(get(&mut b, 7), 0, "reset={reset}");
            packet(&mut b, &[0], 2048);
            assert_eq!(get(&mut b, 7), READY);
        }
    }

    #[test]
    fn review_packet_limits_are_checked_after_cdb_against_actual_data() {
        for (limit, allocation, valid) in [
            (1, 1, true),
            (1, 0, true),
            (0, 0, true),
            (0, 1, false),
            (1, 2, false),
            (3, 3, true),
            (3, 4, false),
            (65535, 36, true),
            (37, 255, true),
        ] {
            let mut b = bus();
            packet(&mut b, &[0x12, 0, 0, 0, allocation], limit);
            if valid {
                assert_eq!(response(&mut b).len(), usize::from(allocation).min(36));
                assert_eq!(get(&mut b, 7), READY);
            } else {
                sense(&mut b, [5, 0x24, 0]);
            }
        }
        for limit in [0, 1, 3] {
            let mut b = bus();
            packet(&mut b, &[0], limit);
            assert_eq!(get(&mut b, 7), READY);
        }
    }

    #[test]
    fn review_packet_snapshots_preserve_zero_and_odd_byte_limits() {
        for (limit, allocation) in [(0, 0), (1, 1), (3, 3), (65535, 36)] {
            let mut b = bus();
            put(&mut b, 4, limit as u8);
            put(&mut b, 5, (limit >> 8) as u8);
            put(&mut b, 7, 0xA0);
            b.port_write(0x170, 2, 0x12).unwrap();
            let snapshot = b.device().save();
            let mut copy = bus();
            copy.device_mut().restore(&snapshot).unwrap();
            for b in [&mut b, &mut copy] {
                for word in [0, allocation, 0, 0, 0] {
                    b.port_write(0x170, 2, word).unwrap();
                }
            }
            let snapshot = b.device().save();
            copy.device_mut().restore(&snapshot).unwrap();
            assert_eq!(response(&mut b), response(&mut copy));
        }
    }

    #[test]
    fn review_dma_rejection_waits_for_full_cdb() {
        let mut b = bus();
        put(&mut b, 1, 1);
        packet(&mut b, &[0x12, 0, 0, 0, 36], 2048);
        assert_eq!(get(&mut b, 7), READY | ERR);
        put(&mut b, 1, 0);
        sense(&mut b, [5, 0x20, 0]);
    }

    #[test]
    fn review_load_and_tray_cycle_preserve_selected_disc() {
        struct OtherMedium;
        impl CdMedia for OtherMedium {
            fn sha256(&self) -> [u8; 32] {
                [0x5A; 32]
            }
            fn name(&self) -> &str {
                "other.iso"
            }
            fn sector_count(&self) -> u32 {
                4
            }
            fn tracks(&self) -> &[CdTrack] {
                Medium.tracks()
            }
            fn read_cooked(&self, _: u32) -> Result<[u8; 2048], CdReadError> {
                Ok([0x5A; 2048])
            }
        }
        let mut b = bus();
        cd(&mut b).add_medium(Box::new(OtherMedium)).unwrap();
        cd(&mut b).change_medium(Some(1)).unwrap();
        packet(&mut b, &[0], 2048);
        sense(&mut b, [6, 0x28, 0]);
        for eject in [false, true] {
            if eject {
                packet(&mut b, &[0x1B, 0, 0, 0, 2], 2048);
                assert_eq!(cd(&mut b).inserted(), None);
                packet(&mut b, &[0], 2048);
                sense(&mut b, [2, 0x3A, 0]);
                packet(&mut b, &[0x1B, 0, 0, 0, 3], 2048);
                sense(&mut b, [6, 0x28, 0]);
            }
            packet(&mut b, &[0x1B, 0, 0, 0, 3], 2048);
            assert_eq!(cd(&mut b).inserted(), Some(1));
            if get(&mut b, 7) & ERR != 0 {
                sense(&mut b, [6, 0x28, 0]);
            }
            packet(&mut b, &[0], 2048);
            if get(&mut b, 7) & ERR != 0 {
                sense(&mut b, [6, 0x28, 0]);
            }
            packet(&mut b, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1], 2048);
            assert_eq!(response(&mut b), vec![0x5A; 2048]);
        }
    }

    #[test]
    fn reset_diagnostics_and_identify_packet_signature() {
        let mut b = bus();
        for command in [None, Some(0x90), Some(8)] {
            if let Some(command) = command {
                put(&mut b, 7, command);
            }
            assert_eq!(
                [
                    get(&mut b, 1),
                    get(&mut b, 2),
                    get(&mut b, 3),
                    get(&mut b, 4),
                    get(&mut b, 5)
                ],
                [1, 1, 1, 0x14, 0xEB]
            );
        }
        put(&mut b, 7, 0xA1);
        assert!(b.device().irq_pending());
        assert_eq!(get(&mut b, 7), READY | DRQ);
        let mut data = Vec::new();
        for _ in 0..256 {
            data.extend_from_slice(&(b.port_read(0x170, 2).unwrap() as u16).to_le_bytes());
        }
        assert_eq!(&data[..2], &0x8580u16.to_le_bytes());
        assert_eq!(get(&mut b, 7), READY);
        put(&mut b, 7, 0xEC);
        assert_eq!(get(&mut b, 7), READY | ERR);
        assert_eq!([get(&mut b, 4), get(&mut b, 5)], [0x14, 0xEB]);
        b.port_write(0x376, 1, 4).unwrap();
        assert_eq!(get(&mut b, 7), 0x80);
        b.port_write(0x376, 1, 0).unwrap();
        assert_eq!([get(&mut b, 4), get(&mut b, 5)], [0x14, 0xEB]);
        put(&mut b, 6, 0xB0);
        assert_eq!(get(&mut b, 7), 0);
        put(&mut b, 7, 0x90);
        assert_eq!([get(&mut b, 4), get(&mut b, 5)], [0x14, 0xEB]);
        b.device_mut().reset();
        assert_eq!([get(&mut b, 4), get(&mut b, 5)], [0x14, 0xEB]);
        put(&mut b, 6, 0xA0);
        assert_eq!(get(&mut b, 7), 0);
    }
    #[test]
    fn inquiry_capacity_ready_seek_and_detection_commands() {
        let mut b = bus();
        packet(&mut b, &[0x12, 0, 0, 0, 36], 8);
        let data = response(&mut b);
        assert_eq!(data.len(), 36);
        assert_eq!(&data[..2], &[5, 0x80]);
        assert_eq!(&data[8..16], b"UNEMU   ");
        packet(&mut b, &[0x25], 65534);
        assert_eq!(response(&mut b), [0, 0, 0, 3, 0, 0, 8, 0]);
        for command in [
            &[0][..],
            &[0x2B, 0, 0, 0, 0, 3],
            &[0x1B, 0, 0, 0, 1],
            &[0x1E, 0, 0, 0, 1],
            &[0x1E, 0, 0, 0, 0],
        ] {
            packet(&mut b, command, 2048);
            assert_eq!(get(&mut b, 7), READY);
            assert_eq!(get(&mut b, 2), 3);
        }
        packet(&mut b, &[0x2B, 0, 0, 0, 0, 4], 2048);
        sense(&mut b, [5, 0x21, 0]);
    }
    #[test]
    fn read_ten_and_twelve_obey_byte_count_blocks_and_check_range() {
        for opcode in [0x28, 0xA8] {
            for limit in [2, 510, 2048, 4096, 65534, 65535] {
                let mut b = bus();
                let mut cdb = [0; 12];
                cdb[0] = opcode;
                cdb[5] = 1;
                cdb[if opcode == 0x28 { 8 } else { 9 }] = 3;
                packet(&mut b, &cdb, limit);
                let data = response(&mut b);
                let expected: Vec<_> = (1..4)
                    .flat_map(|lba| Medium.read_cooked(lba).unwrap())
                    .collect();
                assert_eq!(data, expected, "opcode={opcode:x} limit={limit}");
                cdb[5] = 3;
                packet(&mut b, &cdb, limit);
                sense(&mut b, [5, 0x21, 0]);
                cdb[5] = 0;
                cdb[if opcode == 0x28 { 8 } else { 9 }] = 0;
                packet(&mut b, &cdb, limit);
                assert_eq!(get(&mut b, 7), READY);
            }
        }
    }
    #[test]
    fn toc_lba_msf_leadout_and_multisession() {
        let mut b = bus();
        packet(&mut b, &[0x43, 0, 0, 0, 0, 0, 0, 0, 32], 16);
        assert_eq!(
            response(&mut b),
            [0, 18, 1, 1, 0, 0x14, 1, 0, 0, 0, 0, 0, 0, 0x14, 0xAA, 0, 0, 0, 0, 4]
        );
        packet(&mut b, &[0x43, 2, 0, 0, 0, 0, 0xAA, 0, 32], 2048);
        assert_eq!(
            response(&mut b),
            [0, 10, 1, 1, 0, 0x14, 0xAA, 0, 0, 0, 2, 4]
        );
        packet(&mut b, &[0x43, 0, 1, 0, 0, 0, 0, 0, 32], 2048);
        assert_eq!(response(&mut b).len(), 12);
        packet(&mut b, &[0x43, 0, 2, 0, 0, 0, 0, 0, 32], 2048);
        sense(&mut b, [5, 0x24, 0]);
    }
    #[test]
    fn mode_sense_pages_changeable_defaults_and_allocation() {
        let mut b = bus();
        for page in [1, 0x0D, 0x0E, 0x2A, 0x3F] {
            for control in [0, 0x40, 0x80] {
                for ten in [false, true] {
                    let cdb = if ten {
                        vec![0x5A, 8, page | control, 0, 0, 0, 0, 0, 255]
                    } else {
                        vec![0x1A, 8, page | control, 0, 255]
                    };
                    packet(&mut b, &cdb, 16);
                    let data = response(&mut b);
                    assert_eq!(
                        data[if ten { 8 } else { 4 }],
                        if page == 0x3F { 1 } else { page }
                    );
                    assert_eq!(data[if ten { 3 } else { 2 }], 0x80);
                }
            }
        }
        packet(&mut b, &[0x5A, 0, 0x2A, 0, 0, 0, 0, 0, 7], 2048);
        assert_eq!(response(&mut b).len(), 7);
        packet(&mut b, &[0x5A, 0, 0x31, 0, 0, 0, 0, 0, 255], 2048);
        sense(&mut b, [5, 0x24, 0]);
    }
    #[test]
    fn sense_media_change_unit_attention_and_tray_lock() {
        let mut b = bus();
        packet(&mut b, &[0xFF], 2048);
        sense(&mut b, [5, 0x20, 0]);
        packet(&mut b, &[3, 0, 0, 0, 18], 2048);
        assert_eq!(response(&mut b)[2], 0);
        packet(&mut b, &[0x1E, 0, 0, 0, 1], 2048);
        assert_eq!(cd(&mut b).change_medium(None), Err(CdChangeError::Locked));
        packet(&mut b, &[0x1B, 0, 0, 0, 2], 2048);
        sense(&mut b, [5, 0x53, 2]);
        packet(&mut b, &[0x1E, 0, 0, 0, 0], 2048);
        cd(&mut b).change_medium(None).unwrap();
        packet(&mut b, &[0], 2048);
        sense(&mut b, [2, 0x3A, 0]);
        cd(&mut b).change_medium(Some(0)).unwrap();
        packet(&mut b, &[0x12, 0, 0, 0, 36], 2048);
        response(&mut b);
        packet(&mut b, &[0], 2048);
        sense(&mut b, [6, 0x28, 0]);
        packet(&mut b, &[0], 2048);
        assert_eq!(get(&mut b, 7), READY);
        packet(&mut b, &[0x1B, 0, 0, 0, 2], 2048);
        assert_eq!(cd(&mut b).inserted(), None);
        packet(&mut b, &[3, 0, 0, 0, 18], 2048);
        response(&mut b);
        packet(&mut b, &[0x1B, 0, 0, 0, 3], 2048);
        sense(&mut b, [6, 0x28, 0]);
        packet(&mut b, &[0x1B, 0, 0, 0, 3], 2048);
        assert_eq!(cd(&mut b).inserted(), Some(0));
    }
    #[test]
    fn interrupt_acknowledgement_nien_odd_response_and_invalid_accesses() {
        let mut b = bus();
        packet(&mut b, &[0x12, 0, 0, 0, 5], 2);
        assert!(b.device().irq_pending());
        assert_eq!(b.port_read(0x376, 1).unwrap(), u32::from(READY | DRQ));
        assert!(b.device().irq_pending());
        b.port_write(0x376, 1, 2).unwrap();
        assert!(!b.device().irq_pending());
        b.port_write(0x376, 1, 0).unwrap();
        assert!(b.device().irq_pending());
        assert_eq!(cd(&mut b).change_medium(None), Err(CdChangeError::Busy));
        let before = b.device().save();
        for size in [1, 4] {
            assert!(b.port_read(0x170, size).is_err());
            assert!(b.port_write(0x170, size, 0).is_err());
        }
        b.port_write(0x170, 2, 0xFFFF).unwrap();
        assert_eq!(b.device().save(), before);
        assert_eq!(response(&mut b).len(), 5);
        assert!(!b.device().irq_pending());
        assert_eq!(b.port_read(0x170, 2).unwrap(), 0xFFFF);
    }
    #[test]
    fn snapshots_resume_packet_and_split_sector_reads_and_reject_damage() {
        let mut b = bus();
        put(&mut b, 4, 0);
        put(&mut b, 5, 8);
        put(&mut b, 7, 0xA0);
        b.port_write(0x170, 2, 0x12).unwrap();
        let packet_state = b.device().save();
        let mut packet_copy = bus();
        packet_copy.device_mut().restore(&packet_state).unwrap();
        for device in [&mut b, &mut packet_copy] {
            for word in [0, 36, 0, 0, 0] {
                device.port_write(0x170, 2, word).unwrap();
            }
        }
        assert_eq!(response(&mut b), response(&mut packet_copy));
        packet(&mut b, &[0x28, 0, 0, 0, 0, 0, 0, 0, 4], 510);
        b.port_read(0x170, 2).unwrap();
        let saved = b.device().save();
        let mut target = bus();
        target.device_mut().restore(&saved).unwrap();
        assert_eq!(target.device().save(), saved);
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        for _ in 0..254 {
            expected.extend_from_slice(&(b.port_read(0x170, 2).unwrap() as u16).to_le_bytes());
            actual.extend_from_slice(&(target.port_read(0x170, 2).unwrap() as u16).to_le_bytes());
        }
        expected.extend(response(&mut b));
        actual.extend(response(&mut target));
        assert_eq!(expected, actual);
        for len in 0..saved.len() {
            let before = target.device().save();
            assert!(target.device_mut().restore(&saved[..len]).is_err());
            assert_eq!(target.device().save(), before);
        }
        let mut corrupt = saved.clone();
        corrupt[15] = 9;
        assert!(target.device_mut().restore(&corrupt).is_err());
    }
    #[test]
    fn unreadable_sectors_dma_and_invalid_byte_limit_report_sense() {
        struct BadMedium;
        impl CdMedia for BadMedium {
            fn sha256(&self) -> [u8; 32] {
                Medium.sha256()
            }
            fn name(&self) -> &str {
                "bad.iso"
            }
            fn sector_count(&self) -> u32 {
                Medium.sector_count()
            }
            fn tracks(&self) -> &[CdTrack] {
                Medium.tracks()
            }
            fn read_cooked(&self, _: u32) -> Result<[u8; 2048], CdReadError> {
                Err(CdReadError::Unreadable)
            }
        }
        let mut b = MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(BadMedium)], Some(0)).unwrap(),
        ));
        packet(&mut b, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1], 2048);
        sense(&mut b, [3, 0x11, 0]);
        packet(&mut b, &[0x12, 0, 0, 0, 36], 1);
        sense(&mut b, [5, 0x24, 0]);
        put(&mut b, 1, 1);
        packet(&mut b, &[0x12, 0, 0, 0, 36], 2048);
        assert_eq!(get(&mut b, 7), READY | ERR);
        put(&mut b, 1, 0);
        sense(&mut b, [5, 0x20, 0]);
    }

    #[test]
    fn port_accesses_are_traced_with_bus_time_and_kept_out_of_snapshots() {
        let mut b = bus();
        b.device_mut()
            .set_trace_policy(TracePolicy::Ring { capacity: 8 });
        b.tick(5);
        put(&mut b, 7, 0xA1);
        let status = get(&mut b, 7);
        let events = b.device_mut().take_trace();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            TraceEvent::Port { at, port: 0x177, size: 1, dir: AccessDir::Write, value: 0xA1 }
                if at >= VClock(5)
        ));
        assert!(matches!(
            events[1],
            TraceEvent::Port { port: 0x177, dir: AccessDir::Read, value, .. }
                if value == u32::from(status)
        ));
        let saved = b.device().save();
        put(&mut b, 6, 0);
        assert_eq!(b.device().save()[..saved.len()], saved[..]);
        assert_eq!(b.device().trace_dropped(), 0);
    }
}
