// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only ATAPI CD-ROM, PIO packet transport and cooked CD sectors.
//!
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.
//!
//! | Standard section | Modelled | Omitted / approximation |
//! | --- | --- | --- |
//! | ATA/ATAPI-4, T13/1153D rev. 17, §7 Device register descriptions, §8 Command descriptions (PACKET, IDENTIFY PACKET DEVICE, DEVICE RESET, EXECUTE DEVICE DIAGNOSTIC), §9 Protocol | ATAPI signature, 12-byte packets, CoD/IO interrupt reason, byte-count limited PIO blocks, nIEN, SRST, status acknowledgement | Immediate service; no DMA, overlap, queued commands, electrical timing or slave device |
//! | SFF-8020i rev. 2.6, Command Packet Descriptions: INQUIRY, REQUEST SENSE, TEST UNIT READY, START/STOP UNIT, PREVENT/ALLOW MEDIUM REMOVAL, READ CAPACITY, READ(10), READ(12), READ TOC, MODE SENSE/SELECT, READ SUB-CHANNEL, PLAY AUDIO, PAUSE/RESUME, SEEK; MMC READ CD/MSF, STOP PLAY/SCAN | Cooked/raw/audio sectors, multi-track LBA/MSF TOC, playback, volume, tray lock, fixed sense and unit attention | No writes or physical error correction |
//! | SCSI-2, §7.2 Sense data, §8 All device types, §14 CD-ROM devices; MMC, Command descriptions: READ TOC/PMA/ATIP and MODE SENSE | CHECK CONDITION via ATA ERR and sense-key nibble, ILLEGAL REQUEST for unsupported requests, NOT READY without media | One session; no recording |
//!
//! Media is independent of packet transport: a track list and a cooked-sector
//! read operation leave room for other image formats without changing the PIO
//! state machine. Bases have a verified SHA-256 identity and are never writable.

//! Bulk 16-bit string I/O stops at the command packet or byte-count block
//! boundary (ATA/ATAPI-4 §9, SFF-8020i Packet Command Protocol). Its last word
//! retains ordinary padding, completion and IRQ effects. Shared audio status
//! acknowledgement is bounded to one word; traced transfers stay scalar. See
//! `backlog/docs/design/scheduler.md` §Bulk string port transfers.
//!

use device::{
    AccessDir, Device, DeviceError, NextEvent, TraceBuffer, TraceEvent, TracePolicy, VClock,
};
use std::{cell::RefCell, rc::Rc};
pub mod audio;
pub mod sector;
use audio::CdAudio;

const READY: u8 = 0x40;
const DRQ: u8 = 8;
const ERR: u8 = 1;
const SECTOR: usize = 2048;
const COOKED_READ: u8 = 6;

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
    /// Finish host verification before exposing a selected disc to packet reads.
    /// This runs only at a host boundary and consumes no virtual time.
    fn verify(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
    /// Whether sha256 is a verified identity rather than a pending placeholder.
    fn identity_verified(&self) -> bool {
        true
    }
    /// Verified after insertion. Pending catalogue entries report zero;
    /// consult identity_verified before using it.
    fn sha256(&self) -> [u8; 32];
    fn name(&self) -> &str;
    fn sector_count(&self) -> u32;
    fn tracks(&self) -> &[CdTrack];
    fn read_cooked(&self, lba: u32) -> Result<[u8; SECTOR], CdReadError>;
    /// MMC READ CD: raw channel bytes, excluding optional subchannel/error data.
    fn read_raw(&self, _lba: u32) -> Result<[u8; 2352], CdReadError> {
        Err(CdReadError::IllegalMode)
    }
    fn sector_kind(&self, lba: u32) -> CdSectorKind {
        if self
            .position(lba)
            .is_some_and(|(t, _, _)| t.control_adr & 4 == 0)
        {
            CdSectorKind::Audio
        } else {
            CdSectorKind::Mode1
        }
    }
    /// MMC-2 §6.1.15: resolve XA format independently of the expected type.
    /// Backends with layout metadata can avoid reading a complete raw sector.
    fn read_cd_kind(&self, lba: u32) -> Result<CdSectorKind, CdReadError> {
        let kind = self.sector_kind(lba);
        if kind == CdSectorKind::Mode2 {
            let raw = self.read_raw(lba)?;
            Ok(CdSectorKind::mode2(&std::array::from_fn(|i| raw[16 + i])))
        } else {
            Ok(kind)
        }
    }
    /// Explicit sector-error map seam. Formats with stored error maps can answer
    /// without inspecting channel bytes; CloneCD checks integrity lazily.
    fn sector_error(&self, _lba: u32) -> Result<Option<CdSectorError>, CdReadError> {
        Ok(None)
    }
    /// Recorded packed P–W, twelve bytes per channel, MSB first (ECMA-130 §22).
    /// None selects synthesized position Q; recorded CRCs are never repaired.
    fn subchannel(&self, _lba: u32) -> Result<Option<[u8; 96]>, CdReadError> {
        Ok(None)
    }
    /// Synthesized Q position used when the image has no recorded subchannels.
    fn position(&self, lba: u32) -> Option<(CdTrack, u8, i32)> {
        self.tracks()
            .iter()
            .rev()
            .find(|t| t.start_lba <= lba)
            .map(|&t| (t, 1, (i64::from(lba) - i64::from(t.start_lba)) as i32))
    }
}

/// Sector interpretation for MMC READ CD expected-sector-type checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdSectorKind {
    Audio,
    Mode1,
    Mode2,
    Mode2Form1,
    Mode2Form2,
}
impl CdSectorKind {
    /// MMC-2 §4.2.2, Tables 12–15: XA repeats its four-byte subheader.
    pub fn mode2(subheader: &[u8; 8]) -> Self {
        if subheader[..4] != subheader[4..] {
            Self::Mode2
        } else if subheader[2] & 0x20 != 0 {
            Self::Mode2Form2
        } else {
            Self::Mode2Form1
        }
    }
}

/// Image-declared unreadable sector, mapped to MEDIUM ERROR / 11h/00h.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdSectorError {
    Uncorrectable,
}

/// A failed cooked-sector read, translated to SCSI sense by the packet layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdReadError {
    OutOfRange,
    Unreadable,
    IllegalMode,
    InvalidField,
}

/// A host operation refused at the current packet boundary.
#[derive(Debug, thiserror::Error)]
pub enum CdChangeError {
    #[error(transparent)]
    Verification(#[from] Box<dyn std::error::Error + Send + Sync>),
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
    read_flags: u8,
    read_type: u8,
    select_length: usize,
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
    media: Vec<Rc<dyn CdMedia>>,
    state: State,
    /// Latest bus time seen, for trace timestamps only.
    now: VClock,
    /// Run-scoped access record; not part of hardware snapshots.
    trace: TraceBuffer,
    audio: Rc<RefCell<CdAudio>>,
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
        if let Some(index) = inserted {
            media[index].verify().map_err(CdChangeError::Verification)?;
        }
        let mut drive = Self {
            base,
            control_port,
            media: media.into_iter().map(Rc::from).collect(),
            audio: Rc::new(RefCell::new(CdAudio::default())),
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
        self.media.iter().map(Rc::as_ref)
    }

    /// Optional analogue cable endpoint; no consumer means silent playback.
    pub fn audio(&self) -> Rc<RefCell<CdAudio>> {
        self.audio.clone()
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
        self.media.push(Rc::from(media));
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
        if let Some(i) = index {
            if let Err(error) = self.media[i].verify() {
                self.state.attention |= self.state.inserted.is_some() || self.state.tray.is_some();
                self.state.inserted = None;
                self.state.tray = None;
                self.audio.borrow_mut().stop();
                return Err(CdChangeError::Verification(error));
            }
        }
        if self.state.inserted != index || self.state.tray != index {
            self.state.inserted = index;
            self.state.tray = index;
            self.audio.borrow_mut().stop();
            self.state.attention = true;
        }
        Ok(())
    }
    fn medium(&self) -> Option<&dyn CdMedia> {
        self.state
            .inserted
            .and_then(|i| self.media.get(i))
            .map(Rc::as_ref)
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
        self.audio.borrow_mut().reset();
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
        self.state.read_left = 0;
        self.state.read_offset = 0;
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
        s.read_flags = 0;
        s.read_type = COOKED_READ;
        s.select_length = 0;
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
                let sector =
                    match read_sector(medium.as_ref(), s.read_lba, s.read_flags, s.read_type) {
                        Ok(sector) => sector,
                        Err(_) if !s.buffer.is_empty() => break,
                        Err(CdReadError::OutOfRange) => {
                            self.check(5, 0x21, 0);
                            return;
                        }
                        Err(CdReadError::IllegalMode) => {
                            self.check(5, 0x64, 0);
                            return;
                        }
                        Err(CdReadError::InvalidField) => {
                            self.check(5, 0x24, 0);
                            return;
                        }
                        Err(CdReadError::Unreadable) => {
                            self.check(3, 0x11, 0);
                            return;
                        }
                    };
                let count = (s.limit - s.buffer.len()).min(sector.len() - s.read_offset);
                s.buffer
                    .extend_from_slice(&sector[s.read_offset..s.read_offset + count]);
                s.read_offset += count;
                if s.read_offset == sector.len() {
                    if !current_play_subchannel(&s.packet) {
                        self.audio.borrow_mut().seek(s.read_lba);
                    }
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
        // SFF-8020i §8.4: immediate playback errors belong to the previous
        // operation. INQUIRY leaves them pending; REQUEST SENSE reports them.
        let playback_error = self.audio.borrow().error();
        if let Some([key, asc, ascq]) = playback_error {
            if !matches!(p[0], 0x03 | 0x12) {
                self.check(key, asc, ascq);
                return;
            }
        }
        let be16 = |i| usize::from(u16::from_be_bytes([p[i], p[i + 1]]));
        let be32 = |i| u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
        if !matches!(
            p[0],
            0x00 | 0x03
                | 0x12
                | 0x1B
                | 0x1E
                | 0x25
                | 0x28
                | 0xA8
                | 0x2B
                | 0x43
                | 0x1A
                | 0x5A
                | 0x42
                | 0x45
                | 0x47
                | 0x4B
                | 0x4E
                | 0xBE
                | 0xB9
                | 0x15
                | 0x55
        ) {
            self.check(5, 0x20, 0);
            return;
        }
        if !matches!(p[0], 0x03 | 0x12) {
            if self.medium().is_none() && !matches!(p[0], 0x1B | 0x1E | 0x5A | 0x1A | 0x15 | 0x55) {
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
                let deferred = self.audio.borrow_mut().take_error();
                let [key, asc, ascq] = deferred.unwrap_or(self.state.sense);
                let mut data = vec![0; 18];
                data[0] = if deferred.is_some() { 0x71 } else { 0x70 };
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
                self.audio.borrow_mut().stop();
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
                self.audio.borrow_mut().stop();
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
                if count != 0
                    && self.medium().is_some_and(|m| {
                        m.sector_kind(lba) == CdSectorKind::Audio
                            || m.tracks().iter().any(|t| {
                                t.start_lba >= lba
                                    && t.start_lba < lba + count
                                    && t.control_adr & 4 == 0
                            })
                    })
                {
                    self.check(5, 0x64, 0);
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
                self.audio.borrow_mut().stop();
                if be32(2) >= self.medium().map_or(0, CdMedia::sector_count) {
                    self.check(5, 0x21, 0);
                } else {
                    self.audio.borrow_mut().seek(be32(2));
                    self.complete();
                }
            }
            0x45 | 0x47 => {
                let range = if p[0] == 0x45 {
                    let start = if be32(2) == u32::MAX {
                        self.audio.borrow().position()
                    } else {
                        be32(2)
                    };
                    start.checked_add(be16(7) as u32).map(|end| (start, end))
                } else {
                    let start = if p[3..6] == [255; 3] {
                        Some(self.audio.borrow().position())
                    } else {
                        msf_lba(&p[3..6])
                    };
                    start.zip(msf_lba(&p[6..9]))
                };
                let Some((start, end)) = range else {
                    self.check(5, 0x24, 0);
                    return;
                };
                let Some(medium) = self.state.inserted.and_then(|i| self.media.get(i)).cloned()
                else {
                    self.check(2, 0x3A, 0);
                    return;
                };
                let result = if p[0] == 0x47
                    && p[3..6] == [255; 3]
                    && matches!(self.audio.borrow().status(), 0x11 | 0x12)
                {
                    self.audio.borrow_mut().change_end(end)
                } else {
                    self.audio.borrow_mut().play(medium, start, end)
                };
                match result {
                    Ok(()) => self.complete(),
                    Err(CdReadError::OutOfRange) => self.check(5, 0x21, 0),
                    Err(_) => self.check(5, 0x64, 0),
                }
            }
            0x4B if p[8] & !1 == 0 => {
                let ok = self.audio.borrow_mut().pause_resume(p[8] & 1 != 0);
                if ok {
                    self.complete();
                } else {
                    self.check(5, 0x2C, 0);
                }
            }
            0x4E => {
                self.audio.borrow_mut().stop();
                self.complete();
            }
            0x42 => self.subchannel(p[1] & 2 != 0, p[2], p[3], be16(7)),
            0xBE | 0xB9 => {
                let current = current_play_subchannel(&p);
                if current {
                    if self.audio.borrow().status() != 0x11 {
                        self.check(5, 0x2C, 0);
                        return;
                    }
                } else {
                    self.audio.borrow_mut().stop();
                }
                if p[1] & !0x1C != 0 || p[9] & 1 != 0 || p[9] & 6 == 6 || p[10] > 2 || p[1] >> 2 > 5
                {
                    self.check(5, 0x24, 0);
                    return;
                }
                let range = if p[0] == 0xBE {
                    let count = u32::from_be_bytes([0, p[6], p[7], p[8]]);
                    let start = if current {
                        self.audio.borrow().position()
                    } else {
                        be32(2)
                    };
                    start.checked_add(count).map(|end| (start, end))
                } else {
                    msf_lba(&p[3..6]).zip(msf_lba(&p[6..9]))
                };
                let Some((start, end)) = range else {
                    self.check(5, 0x24, 0);
                    return;
                };
                if start > end || end > self.medium().map_or(0, CdMedia::sector_count) {
                    self.check(5, 0x21, 0);
                    return;
                }
                if (p[9] == 0 && p[10] == 0) || start == end {
                    self.complete();
                    return;
                }
                // Only odd PIO limits need the transfer length. Bound the probe
                // by that limit; content is fetched when each PIO block is filled.
                let expected = if p[1] >> 2 == 0
                    && self
                        .medium()
                        .is_some_and(|m| m.sector_kind(start) == CdSectorKind::Audio)
                {
                    1
                } else {
                    p[1] >> 2
                };
                let mut length = 0u64;
                for lba in start..end {
                    let result = self
                        .medium()
                        .ok_or(CdReadError::Unreadable)
                        .and_then(|m| sector_layout(m, lba, p[9] & !6, expected));
                    match result {
                        Ok(ranges) => {
                            length += ranges.iter().map(|r| r.len() as u64).sum::<u64>()
                                + error_bytes(p[9]) as u64
                                + subchannel_bytes(p[10]) as u64
                        }
                        Err(CdReadError::IllegalMode) => {
                            self.check(5, 0x64, 0);
                            return;
                        }
                        Err(CdReadError::InvalidField) => {
                            self.check(5, 0x24, 0);
                            return;
                        }
                        Err(_) => {
                            self.check(3, 0x11, 0);
                            return;
                        }
                    }
                    if length
                        > if self.state.limit & 1 != 0 {
                            self.state.limit as u64
                        } else {
                            0
                        }
                    {
                        break;
                    }
                }
                if !self.valid_transfer(length) {
                    return;
                }
                if length == 0 {
                    self.complete();
                    return;
                }
                self.state.read_lba = start;
                self.state.read_left = end - start;
                self.state.read_flags = p[9];
                self.state.read_type = expected | (p[10] << 4);
                self.block();
            }
            0x15 | 0x55 => {
                let length = if p[0] == 0x55 {
                    be16(7)
                } else {
                    usize::from(p[4])
                };
                if p[1] != 0x10 || !self.valid_transfer(length as u64) {
                    self.check(5, 0x24, 0);
                    return;
                }
                if length == 0 {
                    self.complete();
                    return;
                }
                if length != if p[0] == 0x55 { 24 } else { 20 } {
                    self.check(5, 0x1A, 0);
                    return;
                }
                self.state.select_length = length;
                self.select_block();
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
                    control_adr: tracks.last().map_or(0x14, |t| t.control_adr),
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
            (0x0E, self.audio.borrow().page(page >> 6 == 2).to_vec()),
            (
                0x2A,
                vec![
                    0, 0, 1, 0x14, 0x29, 0, 2, 0xC2, 0, 2, 0, 0, 2, 0xC2, 0, 0, 0, 0,
                ],
            ),
        ] {
            if code == number || code == 0x3F {
                found = true;
                data.extend_from_slice(&[number, payload.len() as u8]);
                if page >> 6 == 1 {
                    if number == 0x0E {
                        data.extend_from_slice(&CdAudio::changeable_page());
                    } else {
                        data.resize(data.len() + payload.len(), 0);
                    }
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
    fn subchannel(&mut self, msf: bool, subq: u8, format: u8, allocation: usize) {
        if subq & !0x40 != 0 || (subq & 0x40 != 0 && format != 1) {
            self.check(5, 0x24, 0);
            return;
        }
        let status = self.audio.borrow().status();
        let lba = self.audio.borrow().position().min(
            self.medium()
                .map_or(0, |m| m.sector_count().saturating_sub(1)),
        );
        let mut data = vec![0, status, 0, if subq & 0x40 != 0 { 12 } else { 0 }];
        if subq & 0x40 != 0 {
            let recorded = self.medium().map(|m| positional_subchannel(m, lba));
            match recorded {
                Some(Ok(Some(packed))) => {
                    let q = &packed[12..24];
                    data.extend_from_slice(&[
                        1,
                        q[0].rotate_left(4),
                        unbcd(q[1]) as u8,
                        unbcd(q[2]) as u8,
                    ]);
                    if msf {
                        data.extend_from_slice(&[
                            0,
                            unbcd(q[7]) as u8,
                            unbcd(q[8]) as u8,
                            unbcd(q[9]) as u8,
                        ]);
                        data.extend_from_slice(&[
                            0,
                            unbcd(q[3]) as u8,
                            unbcd(q[4]) as u8,
                            unbcd(q[5]) as u8,
                        ]);
                    } else {
                        data.extend_from_slice(&(q_frames(&q[7..10]) as i32 - 150).to_be_bytes());
                        let relative = q_frames(&q[3..6]) as i32;
                        data.extend_from_slice(
                            &(if q[2] == 0 { -relative } else { relative }).to_be_bytes(),
                        );
                    }
                    self.response(data, allocation);
                    return;
                }
                Some(Err(_)) => {
                    self.check(3, 0x11, 0);
                    return;
                }
                _ => {}
            }
            let Some((track, index, relative)) = self.medium().and_then(|m| m.position(lba)) else {
                self.check(5, 0x21, 0);
                return;
            };
            data.extend_from_slice(&[1, track.control_adr, track.number, index]);
            if msf {
                data.extend_from_slice(&msf_address(lba + 150));
                data.extend_from_slice(&msf_address(relative.unsigned_abs()));
            } else {
                data.extend_from_slice(&lba.to_be_bytes());
                data.extend_from_slice(&relative.to_be_bytes());
            }
        }
        self.response(data, allocation);
    }
    fn select_block(&mut self) {
        let s = &mut self.state;
        let left = s.select_length - s.response.len();
        if left == 0 {
            let header = if s.packet[0] == 0x55 { 8 } else { 4 };
            let data = &s.response;
            let descriptors = if header == 8 && data.len() >= 8 {
                usize::from(u16::from_be_bytes([data[6], data[7]]))
            } else if data.len() >= 4 {
                usize::from(data[3])
            } else {
                0
            };
            if data.len() != header + descriptors + 16
                || descriptors != 0
                || data[header..header + 2] != [0x0E, 14]
            {
                self.check(5, 0x26, 0);
                return;
            }
            let ok = self.audio.borrow_mut().set_page(&data[header + 2..]);
            if ok {
                self.complete();
            } else {
                self.check(5, 0x26, 0);
            }
            return;
        }
        let count = left.min(s.limit);
        s.buffer = vec![0; count];
        s.cursor = 0;
        s.phase = 4;
        s.regs[2] = 0;
        s.regs[7] = READY | DRQ;
        let bytes = (count as u16).to_le_bytes();
        s.regs[4] = bytes[0];
        s.regs[5] = bytes[1];
        s.irq = true;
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
        if s.phase == 4 {
            if let Some(word) = write {
                for (i, byte) in word.to_le_bytes().into_iter().enumerate() {
                    if s.cursor + i < s.buffer.len() {
                        s.buffer[s.cursor + i] = byte;
                    }
                }
                s.cursor += 2;
                if s.cursor >= s.buffer.len() {
                    s.response.extend_from_slice(&s.buffer);
                    self.select_block();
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
        // SFF-8020i §10.8.18: completion is one-shot only after the host
        // actually receives the audio status byte, including split responses.
        if s.phase == 2 && s.packet[0] == 0x42 {
            let offset = s.response_cursor - s.buffer.len() + s.cursor;
            if offset <= 1 && offset + 2 > 1 && s.response.len() > 1 {
                self.audio.borrow_mut().acknowledge_status();
            }
        }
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
    fn port_string_limit(&self, port: u16, size: u8, write: bool, elements: u32) -> u32 {
        let s = &self.state;
        if port != self.base
            || size != 2
            || self.trace.policy() != TracePolicy::Off
            || s.regs[6] & 0x10 != 0
            || s.control & 4 != 0
            || s.regs[7] & DRQ == 0
        {
            return 0;
        }
        let remaining = match (s.phase, write) {
            (1, true) => 12 - s.packet_len,
            (4, true) | (2 | 3, false) => s.buffer.len() - s.cursor,
            _ => return 0,
        };
        // The subchannel status acknowledgement changes shared audio state
        // on its own word, so retain that element's ordinary access boundary.
        if s.phase == 2 && s.packet[0] == 0x42 {
            return elements.min(1);
        }
        elements.min(remaining.div_ceil(2) as u32)
    }

    fn port_string_transfer(&mut self, _port: u16, write: bool, buf: &mut [u8]) -> u32 {
        let s = &mut self.state;
        let prefix = buf.len() - 2;
        if s.phase == 1 {
            s.packet[s.packet_len..s.packet_len + prefix].copy_from_slice(&buf[..prefix]);
            s.packet_len += prefix;
        } else {
            if write {
                s.buffer[s.cursor..s.cursor + prefix].copy_from_slice(&buf[..prefix]);
            } else {
                buf[..prefix].copy_from_slice(&s.buffer[s.cursor..s.cursor + prefix]);
            }
            s.cursor += prefix;
        }
        let word = write.then(|| u16::from_le_bytes([buf[prefix], buf[prefix + 1]]));
        let value = self.data(word);
        if !write {
            buf[prefix..].copy_from_slice(&value.to_le_bytes());
        }
        (buf.len() / 2) as u32
    }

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
        self.audio.borrow_mut().advance(now);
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
        let mut bytes = vec![4];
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
        bytes.extend_from_slice(&[s.read_flags, s.read_type]);
        bytes.extend_from_slice(&(s.select_length as u64).to_le_bytes());
        bytes.extend_from_slice(&self.audio.borrow().save());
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
        let version = take(1)?[0];
        if !matches!(version, 2..=4)
            || take(4)?
                != [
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
        if flags[0] & !6 != 0 || flags[1] > 1 || flags[2] > 4 || flags[3] > 1 || flags[4] > 1 {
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
        let audio_state = if version >= 3 {
            let raw = take(2)?;
            s.read_flags = raw[0];
            s.read_type = raw[1];
            let part = take(8)?;
            s.select_length = usize::try_from(u64::from_le_bytes(std::array::from_fn(|i| part[i])))
                .map_err(|_| bad())?;
            Some(take(if version == 4 { 66 } else { 63 })?)
        } else {
            None
        };
        if version < 4 {
            if s.read_flags == 0 {
                s.read_type = COOKED_READ;
            } else if s.read_type == 0
                && self
                    .medium()
                    .is_some_and(|m| m.sector_kind(s.read_lba) == CdSectorKind::Audio)
            {
                s.read_type = 1;
            }
        }
        if bytes.next().is_some()
            || s.packet_len > 12
            || s.packet_len % 2 != 0
            || s.limit > 65535
            || (s.phase == 2 && (s.limit == 0 || s.limit > 65534))
            || s.cursor % 2 != 0
            || s.cursor > s.buffer.len().next_multiple_of(2)
            || s.response_cursor > s.response.len()
            || s.read_offset >= 2352 + 296 + 96
            || s.read_type & 0x0F > COOKED_READ
            || s.read_type >> 4 > 2
            || (s.read_type & 0x0F == COOKED_READ && s.read_type != COOKED_READ)
            || s.read_flags & 1 != 0
            || s.read_flags & 6 == 6
            || s.select_length > 65535
            || (s.phase == 4
                && (s.select_length <= s.response.len()
                    || s.buffer.is_empty()
                    || s.limit == 0
                    || s.cursor >= s.buffer.len()))
            || (s.phase == 1 && s.packet_len >= 12)
            || (matches!(s.phase, 2 | 3) && (s.buffer.is_empty() || s.cursor >= s.buffer.len()))
            || (s.phase != 0 && s.regs[7] & DRQ == 0)
            || (s.read_left > 0
                && self.medium().is_none_or(|m| {
                    match read_sector(m, s.read_lba, s.read_flags, s.read_type) {
                        Ok(sector) => s.read_offset >= sector.len(),
                        // A read failure is delivered only after the buffered block.
                        Err(_) => s.phase != 2 || s.read_offset != 0,
                    }
                }))
            || (s.read_left > 0
                && s.read_lba
                    .checked_add(s.read_left)
                    .is_none_or(|end| end > self.medium().map_or(0, CdMedia::sector_count)))
        {
            return Err(bad());
        }
        if let Some(bytes) = audio_state {
            if !self
                .audio
                .borrow_mut()
                .restore(&bytes, s.inserted.and_then(|i| self.media.get(i)).cloned())
            {
                return Err(bad());
            }
        } else {
            self.audio.borrow_mut().reset();
        }
        self.state = s;
        Ok(())
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

/// MMC addresses are binary MSF; LBA zero begins at absolute 00:02:00.
pub fn msf_lba(msf: &[u8]) -> Option<u32> {
    if msf.len() != 3 || msf[0] >= 100 || msf[1] >= 60 || msf[2] >= 75 {
        return None;
    }
    (u32::from(msf[0]) * 60 * 75 + u32::from(msf[1]) * 75 + u32::from(msf[2])).checked_sub(150)
}
fn msf_address(frames: u32) -> [u8; 4] {
    [
        0,
        (frames / 4500) as u8,
        (frames / 75 % 60) as u8,
        (frames % 75) as u8,
    ]
}
/// MMC-2 §6.1.15, Table 225: legal selections and their actual on-disc fields.
/// Type zero is resolved to data or audio at command start, so it cannot cross
/// between CD-ROM and CD-DA while streaming.
fn sector_layout(
    m: &dyn CdMedia,
    lba: u32,
    flags: u8,
    expected: u8,
) -> Result<Vec<std::ops::Range<usize>>, CdReadError> {
    let kind = m.read_cd_kind(lba)?;
    if !matches!(
        (expected, kind),
        (
            0,
            CdSectorKind::Mode1
                | CdSectorKind::Mode2
                | CdSectorKind::Mode2Form1
                | CdSectorKind::Mode2Form2
        ) | (1, CdSectorKind::Audio)
            | (2, CdSectorKind::Mode1)
            | (3, CdSectorKind::Mode2)
            | (4, CdSectorKind::Mode2Form1)
            | (5, CdSectorKind::Mode2Form2)
    ) {
        return Err(CdReadError::IllegalMode);
    }
    if flags == 0 {
        return Ok(Vec::new());
    }
    if !matches!(flags, 0x10..=0x78 | 0x90..=0xF8) || flags & 7 != 0 {
        return Err(CdReadError::InvalidField);
    }
    if kind == CdSectorKind::Audio {
        return Ok(std::iter::once(0..2352).collect());
    }
    let xa = matches!(kind, CdSectorKind::Mode2Form1 | CdSectorKind::Mode2Form2);
    if matches!(
        flags,
        0x28 | 0x48 | 0x68 | 0x90 | 0x98 | 0xA8 | 0xC0 | 0xC8 | 0xD0 | 0xD8 | 0xE8
    ) || (xa && matches!(flags, 0x30 | 0x38 | 0xB0 | 0xB8))
    {
        return Err(CdReadError::InvalidField);
    }
    let mut ranges = Vec::new();
    if flags & 0x80 != 0 {
        ranges.push(0..12);
    }
    if flags & 0x20 != 0 {
        ranges.push(12..16);
    }
    if xa && flags & 0x40 != 0 {
        ranges.push(16..24);
    }
    let (begin, end) = match kind {
        CdSectorKind::Mode1 => (16, 2064),
        CdSectorKind::Mode2 => (16, 2352),
        CdSectorKind::Mode2Form1 => (24, 2072),
        _ => (24, 2352),
    };
    if flags & 0x10 != 0 {
        ranges.push(begin..end);
    }
    if flags & 8 != 0 && end < 2352 {
        ranges.push(end..2352);
    }
    Ok(ranges)
}
fn error_bytes(flags: u8) -> usize {
    match flags & 6 {
        2 => 294,
        4 => 296,
        _ => 0,
    }
}
fn subchannel_bytes(selection: u8) -> usize {
    match selection {
        1 => 96,
        2 => 16,
        _ => 0,
    }
}
fn read_sector(m: &dyn CdMedia, lba: u32, flags: u8, expected: u8) -> Result<Vec<u8>, CdReadError> {
    let selection = expected >> 4;
    let expected = expected & 0x0F;
    if expected == COOKED_READ {
        if m.sector_error(lba)?.is_some() {
            return Err(CdReadError::Unreadable);
        }
        return m.read_cooked(lba).map(|s| s.to_vec());
    }
    let ranges = sector_layout(m, lba, flags & !6, expected)?;
    let mut result = Vec::new();
    let bad = if ranges.is_empty() && flags & 6 == 0 {
        false
    } else {
        m.sector_error(lba)?.is_some()
    };
    if bad && flags & 6 == 0 {
        return Err(CdReadError::Unreadable);
    }
    if !ranges.is_empty() {
        if flags & 6 == 0 && ranges.len() == 1 && ranges[0] == (16..2064) {
            result.extend_from_slice(&m.read_cooked(lba)?);
        } else {
            let raw = m.read_raw(lba)?;
            for range in ranges {
                result.extend_from_slice(&raw[range]);
            }
        }
    }
    if flags & 6 != 0 {
        // Images preserve sector failure, not the drive's physical C2 locations.
        // Mark every byte suspect rather than inventing a correction pattern.
        if flags & 6 == 4 {
            result.extend_from_slice(&[if bad { 0xFF } else { 0 }, 0]);
        }
        result.extend(std::iter::repeat_n(if bad { 0xFF } else { 0 }, 294));
    }
    if selection != 0 {
        let packed = packed_subchannel(m, lba)?;
        if selection == 1 {
            // MMC raw P–W is one symbol per byte, unlike CloneCD channel blocks.
            result.extend((0..96).map(|bit| {
                (0..8).fold(0, |v, ch| {
                    v | (((packed[ch * 12 + bit / 8] >> (7 - bit % 8)) & 1) << (7 - ch))
                })
            }));
        } else {
            result.extend_from_slice(&packed[12..24]);
            result.extend_from_slice(&[0; 4]);
        }
    }
    Ok(result)
}
/// MMC-2 §6.1.15: this sentinel reads subchannels without interrupting play.
fn current_play_subchannel(packet: &[u8; 12]) -> bool {
    packet[0] == 0xBE && packet[2..6] == [255; 4] && packet[9] == 0 && packet[10] != 0
}
/// MMC-2 §6.1.23 current position requires ADR=1, not catalogue or ISRC Q.
/// ECMA-130 §22.3.2 repeats position in nine of ten sections; cap the search
/// even for malformed recordings, then fall back to the medium's layout.
fn positional_subchannel(m: &dyn CdMedia, lba: u32) -> Result<Option<[u8; 96]>, CdReadError> {
    for at in (lba.saturating_sub(99)..=lba)
        .rev()
        .chain(lba.saturating_add(1)..m.sector_count().min(lba.saturating_add(100)))
    {
        let Some(packed) = m.subchannel(at)? else {
            return Ok(None);
        };
        if packed[12] & 15 == 1 {
            return Ok(Some(packed));
        }
    }
    Ok(None)
}
fn bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}
fn unbcd(value: u8) -> u32 {
    u32::from(value >> 4) * 10 + u32::from(value & 15)
}
fn q_frames(q: &[u8]) -> u32 {
    (unbcd(q[0]) * 60 + unbcd(q[1])) * 75 + unbcd(q[2])
}
fn packed_subchannel(m: &dyn CdMedia, lba: u32) -> Result<[u8; 96], CdReadError> {
    if let Some(recorded) = m.subchannel(lba)? {
        return Ok(recorded);
    }
    let (track, index, relative) = m.position(lba).ok_or(CdReadError::OutOfRange)?;
    let mut packed = [0; 96];
    if index == 0 {
        packed[..12].fill(255);
    }
    let q = &mut packed[12..24];
    q[0] = track.control_adr.rotate_left(4);
    q[1] = bcd(track.number);
    q[2] = bcd(index);
    q[3..6].copy_from_slice(&std::array::from_fn::<_, 3, _>(|i| {
        bcd(msf_address(relative.unsigned_abs())[i + 1])
    }));
    q[7..10].copy_from_slice(&std::array::from_fn::<_, 3, _>(|i| {
        bcd(msf_address(lba + 150)[i + 1])
    }));
    let mut crc = 0u16;
    for &byte in &q[..10] {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = (crc << 1) ^ (0x1021 & 0u16.wrapping_sub(crc >> 15));
        }
    }
    q[10..].copy_from_slice(&(!crc).to_be_bytes());
    Ok(packed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use testkit::MockBus;
    #[test]
    fn first_insert_verification_failure_empties_the_tray_at_a_host_boundary() {
        struct Pending {
            calls: Rc<std::cell::Cell<usize>>,
        }
        impl CdMedia for Pending {
            fn verify(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                self.calls.set(self.calls.get() + 1);
                Err(std::io::Error::other("disc hash mismatch").into())
            }
            fn sha256(&self) -> [u8; 32] {
                [0; 32]
            }
            fn name(&self) -> &str {
                "pending.iso"
            }
            fn sector_count(&self) -> u32 {
                4
            }
            fn tracks(&self) -> &[CdTrack] {
                Medium.tracks()
            }
            fn read_cooked(&self, _: u32) -> Result<[u8; SECTOR], CdReadError> {
                panic!("unverified media must never reach guest reads")
            }
        }
        let calls = Rc::new(std::cell::Cell::new(0));
        let drive = Atapi::new(
            0x170,
            0x376,
            vec![
                Box::new(Medium),
                Box::new(Pending {
                    calls: calls.clone(),
                }),
            ],
            Some(0),
        )
        .unwrap();
        let mut bus = MockBus::new(Box::new(drive));
        assert_eq!(calls.get(), 0);
        assert!(matches!(
            cd(&mut bus).change_medium(Some(1)),
            Err(CdChangeError::Verification(_))
        ));
        assert_eq!(calls.get(), 1);
        assert_eq!(cd(&mut bus).inserted(), None);
        assert!(!cd(&mut bus).activity());
        cd(&mut bus).change_medium(Some(0)).unwrap();
        assert_eq!(cd(&mut bus).inserted(), Some(0));
        assert_eq!(calls.get(), 1);
        cd(&mut bus).change_medium(None).unwrap();
        packet(&mut bus, &[0x5A, 0, 0x2A, 0, 0, 0, 0, 0, 255], 2048);
        sense(&mut bus, [6, 0x28, 0]);
        packet(&mut bus, &[0x5A, 0, 0x2A, 0, 0, 0, 0, 0, 255], 2048);
        assert!(!response(&mut bus).is_empty());
        assert!(matches!(
            cd(&mut bus).change_medium(Some(1)),
            Err(CdChangeError::Verification(_))
        ));
        packet(&mut bus, &[0x5A, 0, 0x2A, 0, 0, 0, 0, 0, 255], 2048);
        assert!(!response(&mut bus).is_empty());
        packet(&mut bus, &[0], 2048);
        sense(&mut bus, [2, 0x3A, 0]);
    }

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
    fn compare_bulk(
        scalar: &mut MockBus,
        bulk: &mut MockBus,
        write: bool,
        bytes: &[u8],
    ) -> Vec<u8> {
        let k = bulk.device().port_string_limit(0x170, 2, write, 4096);
        assert!(k > 0);
        let mut actual = vec![0; k as usize * 2];
        if write {
            actual.copy_from_slice(&bytes[..k as usize * 2]);
        }
        let mut expected = actual.clone();
        for (i, word) in expected.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            if i != 0 {
                scalar.tick(1);
            }
            if write {
                scalar
                    .port_write(0x170, 2, u32::from(u16::from_le_bytes([word[0], word[1]])))
                    .unwrap();
            } else {
                word.copy_from_slice(&(scalar.port_read(0x170, 2).unwrap() as u16).to_le_bytes());
            }
        }
        bulk.tick(u64::from(k - 1));
        assert_eq!(
            bulk.device_mut()
                .port_string_transfer(0x170, write, &mut actual),
            k
        );
        assert_eq!(actual, expected);
        assert_eq!(bulk.device().save(), scalar.device().save());
        assert_eq!(bulk.device().irq_pending(), scalar.device().irq_pending());
        bulk.tick(1);
        scalar.tick(1);
        actual
    }

    #[test]
    fn bulk_packet_reads_preserve_odd_padding_byte_count_blocks_and_completion() {
        for (cdb, limit) in [
            (vec![0x12, 0, 0, 0, 35], 35),
            (vec![0x12, 0, 0, 0, 35], 8),
            (vec![0x28, 0, 0, 0, 0, 0, 0, 0, 3], 512),
        ] {
            let mut scalar = bus();
            let mut bulk = bus();
            for b in [&mut scalar, &mut bulk] {
                packet(b, &cdb, limit);
            }
            while get(&mut scalar, 7) & DRQ != 0 {
                assert_eq!(get(&mut bulk, 7) & DRQ, DRQ);
                let count = u16::from_le_bytes([get(&mut bulk, 4), get(&mut bulk, 5)]);
                let data = compare_bulk(&mut scalar, &mut bulk, false, &[]);
                assert_eq!(data.len(), usize::from(count).div_ceil(2) * 2);
                if !count.is_multiple_of(2) {
                    assert_eq!(data.last(), Some(&0));
                }
            }
            get(&mut bulk, 7);
            assert_eq!(bulk.device().save(), scalar.device().save());
            assert_eq!(bulk.device().port_string_limit(0x170, 2, false, 9), 0);
        }
    }

    #[test]
    fn bulk_packet_outs_handles_cdb_and_mode_select_data_blocks() {
        let mut scalar = bus();
        let mut bulk = bus();
        let mut page = vec![0; 4];
        page.extend_from_slice(&[14, 14]);
        page.extend_from_slice(&cd(&mut scalar).audio().borrow().page(false));
        for b in [&mut scalar, &mut bulk] {
            put(b, 4, 8);
            put(b, 5, 0);
            put(b, 7, 0xA0);
        }
        let cdb = [0x15, 0x10, 0, 0, 20, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(compare_bulk(&mut scalar, &mut bulk, true, &cdb).len(), 12);
        let mut offset = 0;
        while offset < page.len() {
            get(&mut scalar, 7);
            get(&mut bulk, 7);
            offset += compare_bulk(&mut scalar, &mut bulk, true, &page[offset..]).len();
        }
        assert_eq!(get(&mut scalar, 7), READY);
        assert_eq!(get(&mut bulk, 7), READY);
        assert_eq!(bulk.device().save(), scalar.device().save());
    }

    #[test]
    fn bulk_packet_absent_slave_cannot_consume_the_master_data_phase() {
        let mut b = bus();
        packet(&mut b, &[0x12, 0, 0, 0, 35], 35);
        put(&mut b, 6, 0x10);
        let before = b.device().save();
        for write in [false, true] {
            assert_eq!(b.device().port_string_limit(0x170, 2, write, 99), 0);
        }
        assert_eq!(b.port_read(0x170, 2).unwrap(), 0xFFFF);
        b.port_write(0x170, 2, 0xA5A5).unwrap();
        assert_eq!(b.device().save(), before);
        put(&mut b, 6, 0);
        assert_eq!(b.device().port_string_limit(0x170, 2, false, 99), 18);
    }

    #[test]
    fn bulk_packet_declines_idle_wrong_direction_width_and_traces() {
        let mut b = bus();
        assert_eq!(b.device().port_string_limit(0x170, 2, false, 9), 0);
        packet(&mut b, &[0x12, 0, 0, 0, 35], 35);
        let before = b.device().save();
        for (port, size, write) in [
            (0x171, 2, false),
            (0x170, 1, false),
            (0x170, 4, false),
            (0x170, 2, true),
        ] {
            assert_eq!(b.device().port_string_limit(port, size, write, 256), 0);
            assert_eq!(b.device().save(), before);
        }
        b.device_mut()
            .set_trace_policy(TracePolicy::Ring { capacity: 4 });
        assert_eq!(b.device().port_string_limit(0x170, 2, false, 256), 0);
    }

    fn bus() -> MockBus {
        MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(Medium)], Some(0)).unwrap(),
        ))
    }
    pub(super) fn put(bus: &mut MockBus, offset: u16, value: u8) {
        bus.port_write(0x170 + offset, 1, u32::from(value)).unwrap();
    }
    pub(super) fn get(bus: &mut MockBus, offset: u16) -> u8 {
        bus.port_read(0x170 + offset, 1).unwrap() as u8
    }
    pub(super) fn packet(bus: &mut MockBus, cdb: &[u8], limit: u16) {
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
    pub(super) fn response(bus: &mut MockBus) -> Vec<u8> {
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
    pub(super) fn cd(bus: &mut MockBus) -> &mut Atapi {
        bus.device_mut()
            .as_any_mut()
            .unwrap()
            .downcast_mut()
            .unwrap()
    }
    pub(super) fn sense(bus: &mut MockBus, expected: [u8; 3]) {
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
        assert!(matches!(
            cd(&mut b).change_medium(None),
            Err(CdChangeError::Locked)
        ));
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
        assert!(matches!(
            cd(&mut b).change_medium(None),
            Err(CdChangeError::Busy)
        ));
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

#[cfg(test)]
mod mixed_tests {
    use super::{tests::*, *};
    use device::clock::{ClockDomain, Ratio};
    use testkit::MockBus;
    struct Mixed;
    impl CdMedia for Mixed {
        fn sha256(&self) -> [u8; 32] {
            [0x55; 32]
        }
        fn name(&self) -> &str {
            "mixed.cue"
        }
        fn sector_count(&self) -> u32 {
            302
        }
        fn tracks(&self) -> &[CdTrack] {
            &[
                CdTrack {
                    number: 1,
                    start_lba: 0,
                    control_adr: 0x14,
                },
                CdTrack {
                    number: 2,
                    start_lba: 2,
                    control_adr: 0x10,
                },
                CdTrack {
                    number: 3,
                    start_lba: 152,
                    control_adr: 0x10,
                },
            ]
        }
        fn read_cooked(&self, lba: u32) -> Result<[u8; 2048], CdReadError> {
            if lba >= 302 {
                Err(CdReadError::OutOfRange)
            } else if lba >= 2 {
                Err(CdReadError::IllegalMode)
            } else {
                Ok([0xA5; 2048])
            }
        }
        fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
            if lba >= 302 {
                Err(CdReadError::OutOfRange)
            } else {
                Ok(std::array::from_fn(|i| (i as u8).wrapping_add(lba as u8)))
            }
        }
    }
    fn mixed() -> MockBus {
        MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(Mixed)], Some(0)).unwrap(),
        ))
    }
    fn play(bus: &mut MockBus) {
        packet(bus, &[0x45, 0, 0, 0, 0, 2, 0, 0, 225], 0);
        assert_eq!(get(bus, 7), READY);
    }
    fn position(bus: &mut MockBus, msf: bool) -> Vec<u8> {
        packet(
            bus,
            &[0x42, if msf { 2 } else { 0 }, 0x40, 1, 0, 0, 0, 0, 16],
            16,
        );
        response(bus)
    }
    #[test]
    fn mixed_toc_control_bits_leadout_and_absolute_msf_offset() {
        let mut b = mixed();
        packet(&mut b, &[0x43, 0, 0, 0, 0, 0, 0, 0, 64], 64);
        let toc = response(&mut b);
        assert_eq!(&toc[..4], &[0, 34, 1, 3]);
        for (i, (number, control, lba)) in [
            (1, 0x14, 0u32),
            (2, 0x10, 2),
            (3, 0x10, 152),
            (0xAA, 0x10, 302),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(&toc[4 + i * 8..8 + i * 8], &[0, control, number, 0]);
            assert_eq!(&toc[8 + i * 8..12 + i * 8], &lba.to_be_bytes());
        }
        packet(&mut b, &[0x43, 2, 0, 0, 0, 0, 2, 0, 64], 64);
        let toc = response(&mut b);
        assert_eq!(&toc[8..12], &[0, 0, 2, 2]);
        assert_eq!(&toc[24..28], &[0, 0, 6, 2]);
        assert_eq!(msf_lba(&[0, 2, 0]), Some(0));
        assert_eq!(msf_lba(&[0, 1, 74]), None);
        assert_eq!(msf_lba(&[1, 0, 0]), Some(4350));
        for msf in [[0, 60, 0], [0, 2, 75], [100, 0, 0]] {
            assert_eq!(msf_lba(&msf), None);
        }
    }
    #[test]
    fn mixed_play_subchannel_pause_resume_stop_and_completion() {
        let mut b = mixed();
        play(&mut b);
        let sector_clock = ClockDomain::from_hz(Ratio::new(75, 1));
        b.device_mut().tick(VClock(sector_clock.ticks(75)));
        let p = position(&mut b, true);
        assert_eq!(&p[..8], &[0, 0x11, 0, 12, 1, 0x10, 2, 1]);
        assert_eq!(&p[8..], &[0, 0, 3, 2, 0, 0, 1, 0]);
        packet(&mut b, &[0x4B], 0);
        b.device_mut().tick(VClock(sector_clock.ticks(150)));
        let p = position(&mut b, false);
        assert_eq!(p[1], 0x12);
        assert_eq!(&p[8..12], &77u32.to_be_bytes());
        packet(&mut b, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 1], 0);
        b.device_mut().tick(VClock(sector_clock.ticks(225)));
        let p = position(&mut b, true);
        assert_eq!(p[6], 3);
        assert_eq!(&p[12..], &[0; 4]);
        let snapshot = b.device().save();
        b.device_mut().tick(VClock(sector_clock.ticks(300)));
        assert_eq!(position(&mut b, false)[1], 0x13);
        assert_eq!(position(&mut b, false)[1], 0x15);
        b.device_mut().restore(&snapshot).unwrap();
        assert_eq!(position(&mut b, false)[1], 0x11);
        packet(&mut b, &[0x4E], 0);
        assert_eq!(position(&mut b, false)[1], 0x15);
        packet(&mut b, &[0x47, 0, 0, 0, 2, 2, 0, 3, 2], 0);
        assert_eq!(position(&mut b, false)[1], 0x11);
        packet(&mut b, &[0x45, 0, 0, 0, 0, 0, 0, 0, 1], 0);
        sense(&mut b, [5, 0x64, 0]);
    }
    #[test]
    fn mixed_read_cd_raw_msf_split_pio_and_audio_read_errors() {
        let mut b = mixed();
        for opcode in [0x28, 0xA8] {
            let mut cdb = [opcode, 0, 0, 0, 0, 2, 0, 0, 1, 0, 0, 0];
            if opcode == 0xA8 {
                cdb[8] = 0;
                cdb[9] = 1;
            }
            packet(&mut b, &cdb, 512);
            sense(&mut b, [5, 0x64, 0]);
        }
        for cdb in [
            [0xBE, 4, 0, 0, 0, 2, 0, 0, 2, 0x10, 0, 0],
            [0xB9, 4, 0, 0, 2, 2, 0, 2, 4, 0x10, 0, 0],
        ] {
            packet(&mut b, &cdb, 510);
            let raw = response(&mut b);
            let expected: Vec<_> = (2..4)
                .flat_map(|lba| Mixed.read_raw(lba).unwrap())
                .collect();
            assert_eq!(raw, expected);
        }
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 0, 0, 0, 1, 0xF8], 512);
        assert_eq!(response(&mut b), Mixed.read_raw(0).unwrap());
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 2, 0, 0, 1, 0xF8], 512);
        sense(&mut b, [5, 0x64, 0]);
        packet(&mut b, &[0xBE, 4, 0, 0, 0, 2, 0, 0, 1, 0x10, 1], 512);
        let raw = response(&mut b);
        assert_eq!(&raw[..2352], &Mixed.read_raw(2).unwrap());
        assert_eq!(raw.len(), 2352 + 96);
        let q: [u8; 12] = std::array::from_fn(|byte| {
            (0..8).fold(0, |v, bit| {
                v | (((raw[2352 + byte * 8 + bit] >> 6) & 1) << (7 - bit))
            })
        });
        assert_eq!(&q[..10], &[1, 2, 1, 0, 0, 0, 0, 0, 2, 2]);
        assert_eq!(&q[10..], &[87, 46]);
    }
    #[test]
    fn mixed_audio_page_six_routes_and_scales_the_live_pcm() {
        let mut b = mixed();
        let events = Rc::new(RefCell::new(Vec::new()));
        let writer = events.clone();
        cd(&mut b)
            .audio()
            .borrow_mut()
            .observe_output(move |e| writer.borrow_mut().push(e));
        play(&mut b);
        let pcm =
            |events: &Rc<RefCell<Vec<crate::sb16::Output>>>| match *events.borrow().last().unwrap()
            {
                crate::sb16::Output::Frame { pcm, .. } => pcm,
                _ => panic!("expected a held CD frame"),
            };
        assert_eq!(pcm(&events), [770, 1284]);
        let page = [
            0, 0, 0, 0, 14, 14, 4, 0, 0, 0, 0, 75, 1, 128, 2, 0, 0, 0, 0, 0,
        ];
        packet(&mut b, &[0x15, 0x10, 0, 0, 20], 6);
        for word in page.as_chunks::<2>().0 {
            b.port_write(0x170, 2, u32::from(u16::from_le_bytes(*word)))
                .unwrap();
        }
        assert_eq!(get(&mut b, 7), READY);
        assert_eq!(pcm(&events), [386, 0]);
        assert_eq!(position(&mut b, false)[1], 0x11);
        packet(&mut b, &[0x28, 0, 0, 0, 0, 1, 0, 0, 1], 510);
        assert_eq!(response(&mut b), vec![0xA5; 2048]);
        let p = position(&mut b, false);
        assert_eq!(p[1], 0x15);
        assert_eq!(p[6], 1);
        assert_eq!(&p[8..12], &1u32.to_be_bytes());
    }

    #[test]
    fn mixed_audio_volume_page_mode_select_data_out_and_snapshot() {
        let mut b = mixed();
        packet(&mut b, &[0x5A, 0, 0x0E, 0, 0, 0, 0, 0, 24], 24);
        let mut data = response(&mut b);
        assert_eq!(
            &data[8..],
            &[14, 14, 4, 0, 0, 0, 0, 75, 1, 255, 2, 255, 0, 0, 0, 0]
        );
        data[..8].fill(0);
        data[17] = 128;
        data[19] = 0;
        packet(&mut b, &[0x55, 0x10, 0, 0, 0, 0, 0, 0, 24], 8);
        assert_eq!(get(&mut b, 2), 0);
        for (i, word) in data.as_chunks::<2>().0.iter().enumerate() {
            b.port_write(0x170, 2, u32::from(u16::from_le_bytes(*word)))
                .unwrap();
            if i == 2 {
                let snapshot = b.device().save();
                b.device_mut().restore(&snapshot).unwrap();
            }
        }
        assert_eq!(get(&mut b, 7), READY);
        packet(&mut b, &[0x5A, 0, 0x0E, 0, 0, 0, 0, 0, 24], 24);
        let page = response(&mut b);
        assert_eq!(page[17], 128);
        assert_eq!(page[19], 0);
        packet(&mut b, &[0x5A, 0, 0x8E, 0, 0, 0, 0, 0, 24], 24);
        let page = response(&mut b);
        assert_eq!(page[17], 255);
        assert_eq!(page[19], 255);
        packet(&mut b, &[0x1A, 0, 0x4E, 0, 20], 20);
        let page = response(&mut b);
        assert_eq!(page[13], 255);
        assert_eq!(page[15], 255);
        data[8] = 0x2A;
        packet(&mut b, &[0x55, 0x10, 0, 0, 0, 0, 0, 0, 24], 24);
        for word in data.as_chunks::<2>().0 {
            b.port_write(0x170, 2, u32::from(u16::from_le_bytes(*word)))
                .unwrap();
        }
        sense(&mut b, [5, 0x26, 0]);
    }
    struct Formats;
    impl CdMedia for Formats {
        fn sha256(&self) -> [u8; 32] {
            [0x33; 32]
        }
        fn name(&self) -> &str {
            "formats.cue"
        }
        fn sector_count(&self) -> u32 {
            5
        }
        fn tracks(&self) -> &[CdTrack] {
            &[
                CdTrack {
                    number: 1,
                    start_lba: 0,
                    control_adr: 0x14,
                },
                CdTrack {
                    number: 2,
                    start_lba: 4,
                    control_adr: 0x10,
                },
            ]
        }
        fn sector_kind(&self, lba: u32) -> CdSectorKind {
            match lba {
                0 => CdSectorKind::Mode1,
                4 => CdSectorKind::Audio,
                _ => CdSectorKind::Mode2,
            }
        }
        fn read_cooked(&self, lba: u32) -> Result<[u8; 2048], CdReadError> {
            let raw = self.read_raw(lba)?;
            let offset = match lba {
                0 => 16,
                2 => 24,
                _ => return Err(CdReadError::IllegalMode),
            };
            Ok(raw[offset..offset + 2048].try_into().unwrap())
        }
        fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
            let mut raw = std::array::from_fn(|i| (i as u8).wrapping_add(lba as u8));
            if lba == 2 || lba == 3 {
                raw[16..24].fill(0);
                if lba == 3 {
                    raw[18] = 0x20;
                    raw[22] = 0x20;
                }
            }
            Ok(raw)
        }
    }
    fn with_media(media: impl CdMedia + 'static) -> MockBus {
        MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(media)], Some(0)).unwrap(),
        ))
    }
    fn read_cd(b: &mut MockBus, lba: u8, count: u8, expected: u8, flags: u8, limit: u16) {
        packet(
            b,
            &[0xBE, expected << 2, 0, 0, 0, lba, 0, 0, count, flags],
            limit,
        );
    }
    #[test]
    fn fix_read_cd_expected_type_filters_actual_format() {
        for (lba, expected, begin, end) in [(1, 3, 16, 2352), (2, 4, 24, 2072), (3, 5, 24, 2352)] {
            let mut b = with_media(Formats);
            for filter in [0, expected] {
                read_cd(&mut b, lba, 1, filter, 0x10, 512);
                assert_eq!(
                    response(&mut b),
                    Formats.read_raw(u32::from(lba)).unwrap()[begin..end]
                );
            }
            for other in [3, 4, 5].into_iter().filter(|v| *v != expected) {
                read_cd(&mut b, lba, 1, other, 0x10, 512);
                sense(&mut b, [5, 0x64, 0]);
            }
        }
    }
    #[test]
    fn fix_read_cd_any_stops_at_audio_data_transition() {
        let mut b = mixed();
        read_cd(&mut b, 1, 2, 0, 0xF8, 2352);
        assert_eq!(
            b.port_read(0x170, 2).unwrap() as u16,
            u16::from_le_bytes([1, 2])
        );
        for _ in 1..1176 {
            b.port_read(0x170, 2).unwrap();
        }
        sense(&mut b, [5, 0x64, 0]);
        assert_eq!(get(&mut b, 7) & DRQ, 0);
    }
    #[test]
    fn fix_read_cd_field_selection_table() {
        let mut b = with_media(Formats);
        read_cd(&mut b, 4, 1, 1, 0x20, 512);
        assert_eq!(get(&mut b, 7), READY | DRQ);
        assert_eq!(response(&mut b), Formats.read_raw(4).unwrap());
        read_cd(&mut b, 0, 1, 2, 0x90, 512);
        sense(&mut b, [5, 0x24, 0]);
        // Independent expected lengths for MMC-2 Table 225, columns in media order.
        let rows: [(u8, [Option<usize>; 5]); 28] = [
            (
                0x10,
                [Some(2048), Some(2336), Some(2048), Some(2328), Some(2352)],
            ),
            (
                0x18,
                [Some(2336), Some(2336), Some(2328), Some(2328), Some(2352)],
            ),
            (0x20, [Some(4), Some(4), Some(4), Some(4), Some(2352)]),
            (0x28, [None, None, None, None, Some(2352)]),
            (0x30, [Some(2052), Some(2340), None, None, Some(2352)]),
            (0x38, [Some(2340), Some(2340), None, None, Some(2352)]),
            (0x40, [Some(0), Some(0), Some(8), Some(8), Some(2352)]),
            (0x48, [None, None, None, None, Some(2352)]),
            (
                0x50,
                [Some(2048), Some(2336), Some(2056), Some(2336), Some(2352)],
            ),
            (
                0x58,
                [Some(2336), Some(2336), Some(2336), Some(2336), Some(2352)],
            ),
            (0x60, [Some(4), Some(4), Some(12), Some(12), Some(2352)]),
            (0x68, [None, None, None, None, Some(2352)]),
            (
                0x70,
                [Some(2052), Some(2340), Some(2060), Some(2340), Some(2352)],
            ),
            (
                0x78,
                [Some(2340), Some(2340), Some(2340), Some(2340), Some(2352)],
            ),
            (0x90, [None, None, None, None, Some(2352)]),
            (0x98, [None, None, None, None, Some(2352)]),
            (0xA0, [Some(16), Some(16), Some(16), Some(16), Some(2352)]),
            (0xA8, [None, None, None, None, Some(2352)]),
            (0xB0, [Some(2064), Some(2352), None, None, Some(2352)]),
            (0xB8, [Some(2352), Some(2352), None, None, Some(2352)]),
            (0xC0, [None, None, None, None, Some(2352)]),
            (0xC8, [None, None, None, None, Some(2352)]),
            (0xD0, [None, None, None, None, Some(2352)]),
            (0xD8, [None, None, None, None, Some(2352)]),
            (0xE0, [Some(16), Some(16), Some(24), Some(24), Some(2352)]),
            (0xE8, [None, None, None, None, Some(2352)]),
            (
                0xF0,
                [Some(2064), Some(2352), Some(2072), Some(2352), Some(2352)],
            ),
            (
                0xF8,
                [Some(2352), Some(2352), Some(2352), Some(2352), Some(2352)],
            ),
        ];
        for (flags, lengths) in rows {
            for (lba, len) in lengths.into_iter().enumerate() {
                let mut b = with_media(Formats);
                read_cd(&mut b, lba as u8, 1, [2, 3, 4, 5, 1][lba], flags, 512);
                if let Some(len) = len {
                    assert_eq!(get(&mut b, 7) & ERR, 0, "flags={flags:02x} lba={lba}");
                    let data = response(&mut b);
                    assert_eq!(data.len(), len, "flags={flags:02x} lba={lba}");
                    if lba == 4 {
                        assert_eq!(data, Formats.read_raw(4).unwrap());
                    }
                } else {
                    sense(&mut b, [5, 0x24, 0]);
                }
            }
        }
    }
    #[test]
    fn fix_read_cd_empty_selection_is_not_cooked_read() {
        for audio in [false, true] {
            let mut b = mixed();
            if audio {
                read_cd(&mut b, 2, 1, 0, 0x10, 512);
            } else {
                packet(&mut b, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1], 512);
            }
            let mut legacy = b.device().save();
            if legacy[0] == 4 {
                let type_offset = legacy.len() - 75;
                legacy[type_offset] = 0;
                legacy.truncate(legacy.len() - 3);
                legacy[0] = 3;
            }
            b.device_mut().restore(&legacy).unwrap();
            let expected = if audio {
                Mixed.read_raw(2).unwrap().to_vec()
            } else {
                vec![0xA5; 2048]
            };
            assert_eq!(response(&mut b), expected);
        }
        let mut b = mixed();
        for lba in [0, 2] {
            read_cd(&mut b, lba, 1, 0, 0, 0);
            assert_eq!(get(&mut b, 7), READY);
            assert!(response(&mut b).is_empty());
        }
        packet(&mut b, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1], 512);
        assert_eq!(response(&mut b), vec![0xA5; 2048]);
    }
    struct AudioDataGap;
    impl CdMedia for AudioDataGap {
        fn sha256(&self) -> [u8; 32] {
            [0x66; 32]
        }
        fn name(&self) -> &str {
            "audio-data.cue"
        }
        fn sector_count(&self) -> u32 {
            10
        }
        fn tracks(&self) -> &[CdTrack] {
            &[
                CdTrack {
                    number: 1,
                    start_lba: 0,
                    control_adr: 0x10,
                },
                CdTrack {
                    number: 2,
                    start_lba: 5,
                    control_adr: 0x14,
                },
            ]
        }
        fn sector_kind(&self, lba: u32) -> CdSectorKind {
            if lba < 3 {
                CdSectorKind::Audio
            } else {
                CdSectorKind::Mode1
            }
        }
        fn position(&self, lba: u32) -> Option<(CdTrack, u8, i32)> {
            let track = self.tracks()[usize::from(lba >= 3)];
            Some((
                track,
                if lba == 3 || lba == 4 { 0 } else { 1 },
                lba as i32 - track.start_lba as i32,
            ))
        }
        fn read_cooked(&self, _: u32) -> Result<[u8; 2048], CdReadError> {
            Ok([0; 2048])
        }
        fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
            Mixed.read_raw(lba)
        }
    }
    #[test]
    fn fix_audio_into_data_errors_at_pregap_without_sink_dependency() {
        for connected in [false, true] {
            let mut b = with_media(AudioDataGap);
            if connected {
                cd(&mut b).audio().borrow_mut().observe_output(|_| {});
            }
            packet(&mut b, &[0x45, 0, 0, 0, 0, 0, 0, 0, 10], 0);
            let boundary = ClockDomain::from_hz(Ratio::new(75, 1)).ticks(3);
            b.device_mut().tick(VClock(boundary - 1));
            assert_eq!(position(&mut b, false)[1], 0x11);
            b.device_mut().tick(VClock(boundary));
            packet(&mut b, &[0x12, 0, 0, 0, 36], 36);
            assert_eq!(response(&mut b).len(), 36);
            packet(&mut b, &[0], 0);
            assert_eq!(get(&mut b, 7), READY | ERR);
            let snapshot = b.device().save();
            b.device_mut().restore(&snapshot).unwrap();
            packet(&mut b, &[3, 0, 0, 0, 18], 18);
            let data = response(&mut b);
            assert_eq!(data[0], 0x71);
            assert_eq!(
                [data[2], data[12], data[13]],
                [5, 0x63, 0],
                "connected={connected}"
            );
            packet(&mut b, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 16], 0);
            sense(&mut b, [5, 0x24, 0]);
            assert_eq!(cd(&mut b).audio().borrow().status(), 0x14);
            let p = position(&mut b, false);
            assert_eq!(p[1], 0x14);
            assert_eq!(&p[8..12], &3u32.to_be_bytes());
        }
    }
    #[test]
    fn fix_play_msf_current_preserves_sample_and_fractional_clock() {
        let mut b = mixed();
        let events = Rc::new(RefCell::new(Vec::new()));
        let writer = events.clone();
        cd(&mut b)
            .audio()
            .borrow_mut()
            .observe_output(move |e| writer.borrow_mut().push(e));
        play(&mut b);
        let clock = ClockDomain::from_hz(Ratio::new(44100, 1));
        let at = clock.ticks(137) + 3;
        b.device_mut().tick(VClock(at));
        let before = cd(&mut b).audio().borrow().save();
        events.borrow_mut().clear();
        packet(&mut b, &[0x47, 0, 0, 255, 255, 255, 0, 5, 0], 0);
        let after = cd(&mut b).audio().borrow().save();
        assert_eq!(&before[15..39], &after[15..39]);
        assert_eq!(&before[47..], &after[47..]);
        assert!(events.borrow().is_empty());
        b.device_mut().tick(VClock(clock.ticks(138)));
        let expected = Mixed.read_raw(2).unwrap();
        match *events.borrow().last().unwrap() {
            crate::sb16::Output::Frame { at, pcm, .. } => {
                assert_eq!(at, VClock(clock.ticks(138)));
                assert_eq!(
                    pcm,
                    [
                        i16::from_le_bytes([expected[552], expected[553]]),
                        i16::from_le_bytes([expected[554], expected[555]])
                    ]
                );
            }
            _ => panic!("expected next sample"),
        };
    }
    fn sotc(b: &mut MockBus, enabled: bool) {
        let mut page = vec![0; 4];
        page.extend_from_slice(&[14, 14]);
        let mut values = cd(b).audio().borrow().page(false);
        values[0] = (values[0] & !2) | if enabled { 2 } else { 0 };
        page.extend_from_slice(&values);
        packet(b, &[0x15, 0x10, 0, 0, 20], 20);
        for word in page.as_chunks::<2>().0 {
            b.port_write(0x170, 2, u32::from(u16::from_le_bytes(*word)))
                .unwrap();
        }
        assert_eq!(get(b, 7), READY);
    }
    #[test]
    fn fix_sotc_changes_current_play_and_retains_requested_end() {
        let clock = ClockDomain::from_hz(Ratio::new(75, 1));
        for connected in [false, true] {
            for initial in [false, true] {
                let mut b = mixed();
                if connected {
                    cd(&mut b).audio().borrow_mut().observe_output(|_| {});
                }
                sotc(&mut b, initial);
                play(&mut b);
                b.device_mut().tick(VClock(clock.ticks(100)));
                sotc(&mut b, !initial);
                let snapshot = b.device().save();
                b.device_mut().restore(&snapshot).unwrap();
                b.device_mut().tick(VClock(clock.ticks(150)));
                assert_eq!(
                    position(&mut b, false)[1],
                    if initial { 0x11 } else { 0x13 }
                );
                if initial {
                    b.device_mut().tick(VClock(clock.ticks(225)));
                    assert_eq!(position(&mut b, false)[1], 0x13);
                }
            }
        }
    }
    #[test]
    fn fix_subchannel_status_is_consumed_only_on_transfer() {
        let mut b = mixed();
        play(&mut b);
        b.device_mut()
            .tick(VClock(ClockDomain::from_hz(Ratio::new(75, 1)).ticks(225)));
        packet(&mut b, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 16], 0);
        sense(&mut b, [5, 0x24, 0]);
        assert_eq!(cd(&mut b).audio().borrow().status(), 0x13);
        packet(&mut b, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 1], 1);
        assert_eq!(response(&mut b), vec![0]);
        assert_eq!(cd(&mut b).audio().borrow().status(), 0x13);
        packet(&mut b, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 16], 16);
        assert_eq!(cd(&mut b).audio().borrow().status(), 0x13);
        let snapshot = b.device().save();
        b.device_mut().restore(&snapshot).unwrap();
        assert_eq!(b.port_read(0x170, 2).unwrap() as u16, 0x1300);
        assert_eq!(cd(&mut b).audio().borrow().status(), 0x15);
        response(&mut b);
        assert_eq!(position(&mut b, false)[1], 0x15);
    }
    struct Counted {
        reads: Rc<RefCell<Vec<u32>>>,
    }
    impl CdMedia for Counted {
        fn sha256(&self) -> [u8; 32] {
            [0x77; 32]
        }
        fn name(&self) -> &str {
            "counted.bin"
        }
        fn sector_count(&self) -> u32 {
            10000
        }
        fn tracks(&self) -> &[CdTrack] {
            &[CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x14,
            }]
        }
        fn read_cooked(&self, _: u32) -> Result<[u8; 2048], CdReadError> {
            Ok([0; 2048])
        }
        fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
            self.reads.borrow_mut().push(lba);
            Ok([lba as u8; 2352])
        }
    }
    #[test]
    fn fix_read_cd_reads_content_only_for_current_pio_block() {
        let reads = Rc::new(RefCell::new(Vec::new()));
        let mut b = with_media(Counted {
            reads: reads.clone(),
        });
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 0, 0, 0x13, 0x88, 0xF8], 512);
        assert_eq!(get(&mut b, 7), READY | DRQ);
        assert_eq!(&*reads.borrow(), &[0]);
        for _ in 0..256 {
            assert_eq!(b.port_read(0x170, 2).unwrap(), 0);
        }
        assert!(reads.borrow().iter().all(|lba| *lba == 0));
        put(&mut b, 7, 0x08);
        assert_eq!(reads.borrow().iter().copied().max(), Some(0));
    }
}

#[cfg(test)]
mod recorded_media_tests {
    use super::tests::{cd, packet, put, response, sense};
    use super::*;
    use device::clock::{ClockDomain, Ratio};
    use testkit::MockBus;
    struct Recorded;
    impl CdMedia for Recorded {
        fn name(&self) -> &str {
            "generated.ccd"
        }
        fn sha256(&self) -> [u8; 32] {
            [0xCD; 32]
        }
        fn tracks(&self) -> &[CdTrack] {
            &[CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x14,
            }]
        }
        fn sector_count(&self) -> u32 {
            4
        }
        fn read_cooked(&self, _: u32) -> Result<[u8; 2048], CdReadError> {
            Ok([0x5A; 2048])
        }
        fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
            Ok([lba as u8; 2352])
        }
        fn sector_error(&self, lba: u32) -> Result<Option<CdSectorError>, CdReadError> {
            Ok((lba == 1).then_some(CdSectorError::Uncorrectable))
        }
        fn subchannel(&self, _: u32) -> Result<Option<[u8; 96]>, CdReadError> {
            let mut packed = std::array::from_fn(|i| i as u8);
            // Deliberately differs from the layout position and carries a bad CRC.
            packed[12..24].copy_from_slice(&[
                0x41, 0x12, 0x01, 0, 0x12, 0x34, 0, 0, 0x23, 0x45, 0xFE, 0xDC,
            ]);
            Ok(Some(packed))
        }
    }
    fn bus() -> MockBus {
        MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(Recorded)], Some(0)).unwrap(),
        ))
    }
    #[test]
    fn recorded_error_map_fails_cooked_and_unflagged_raw_but_flagged_raw_preserves_bytes() {
        let mut b = bus();
        for opcode in [0x28, 0xA8] {
            let mut cdb = [0; 12];
            cdb[0] = opcode;
            cdb[5] = 1;
            cdb[if opcode == 0x28 { 8 } else { 9 }] = 1;
            packet(&mut b, &cdb, 512);
            sense(&mut b, [3, 0x11, 0]);
            cdb[5] = 0;
            packet(&mut b, &cdb, 512);
            assert_eq!(response(&mut b), [0x5A; 2048]);
        }
        for flags in [0x10, 0xF8] {
            packet(&mut b, &[0xBE, 8, 0, 0, 0, 1, 0, 0, 1, flags], 512);
            sense(&mut b, [3, 0x11, 0]);
        }
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 1, 0, 0, 1, 0xFA], 512);
        let bytes = response(&mut b);
        assert_eq!(&bytes[..2352], &[1; 2352]);
        assert_eq!(&bytes[2352..], &[255; 294]);
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 0, 0, 0, 1, 0xFC], 512);
        let bytes = response(&mut b);
        assert_eq!(&bytes[..2352], &[0; 2352]);
        assert_eq!(&bytes[2352..], &[0; 296]);
    }
    #[test]
    fn recorded_subchannel_current_position_and_read_cd_preserve_q_crc_and_pw() {
        let mut b = bus();
        packet(&mut b, &[0x42, 2, 0x40, 1, 0, 0, 0, 0, 16], 16);
        assert_eq!(
            response(&mut b),
            [0, 0x15, 0, 12, 1, 0x14, 12, 1, 0, 0, 23, 45, 0, 0, 12, 34]
        );
        packet(&mut b, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 16], 16);
        let bytes = response(&mut b);
        assert_eq!(&bytes[8..12], &1620i32.to_be_bytes());
        assert_eq!(&bytes[12..], &934i32.to_be_bytes());
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 0, 0, 0, 1, 0, 2], 8);
        let saved = b.device().save();
        let mut restored = bus();
        restored.device_mut().restore(&saved).unwrap();
        let q = response(&mut b);
        assert_eq!(response(&mut restored), q);
        assert_eq!(&q[..12], &Recorded.subchannel(0).unwrap().unwrap()[12..24]);
        assert_eq!(&q[12..], &[0; 4]);
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 0, 0, 0, 1, 0, 1], 14);
        let raw = response(&mut b);
        let packed = Recorded.subchannel(0).unwrap().unwrap();
        for channel in 0..8 {
            for byte in 0..12 {
                let decoded = (0..8).fold(0, |v, bit| {
                    v | (((raw[byte * 8 + bit] >> (7 - channel)) & 1) << (7 - bit))
                });
                assert_eq!(decoded, packed[channel * 12 + byte]);
            }
        }
        assert_eq!(cd(&mut b).inserted(), Some(0));
    }
    #[test]
    fn error_blocks_start_with_block_or_and_subchannel_combines_with_raw_data() {
        let mut b = bus();
        packet(&mut b, &[0xBE, 8, 0, 0, 0, 1, 0, 0, 1, 0xFC, 2], 512);
        let bytes = response(&mut b);
        assert_eq!(&bytes[..2352], &[1; 2352]);
        assert_eq!(&bytes[2352..2354], &[255, 0]);
        assert_eq!(&bytes[2354..2648], &[255; 294]);
        assert_eq!(
            &bytes[2648..2660],
            &Recorded.subchannel(1).unwrap().unwrap()[12..24]
        );
        assert_eq!(&bytes[2660..], &[0; 4]);
        packet(&mut b, &[0x1A, 0, 0x2A, 0, 32], 32);
        assert_eq!(response(&mut b)[9] & 0x14, 0x14);
        for (flags, selection) in [(0xFE, 0), (0, 3)] {
            packet(
                &mut b,
                &[0xBE, 8, 0, 0, 0, 0, 0, 0, 1, flags, selection],
                512,
            );
            sense(&mut b, [5, 0x24, 0]);
        }
    }
    #[test]
    fn fix_round_snapshot_after_terminal_read_error_restores() {
        for cdb in [
            vec![0x28, 0, 0, 0, 0, 1, 0, 0, 1],
            vec![0xBE, 8, 0, 0, 0, 1, 0, 0, 1, 0x10],
        ] {
            let mut b = bus();
            packet(&mut b, &cdb, 512);
            let saved = b.device().save();
            let mut restored = bus();
            restored.device_mut().restore(&saved).unwrap();
            assert_eq!(restored.device().save(), saved);
            sense(&mut restored, [3, 0x11, 0]);
        }
    }
    #[test]
    fn fix_round_snapshot_preserves_buffer_before_pending_read_error() {
        for cdb in [
            vec![0x28, 0, 0, 0, 0, 0, 0, 0, 2],
            vec![0xBE, 8, 0, 0, 0, 0, 0, 0, 2, 0x10],
        ] {
            let mut b = bus();
            packet(&mut b, &cdb, 4096);
            assert_eq!(b.port_read(0x170, 2).unwrap(), 0x5A5A);
            let saved = b.device().save();
            let mut restored = bus();
            restored.device_mut().restore(&saved).unwrap();
            for _ in 0..1023 {
                assert_eq!(restored.port_read(0x170, 2).unwrap(), 0x5A5A);
                assert_eq!(b.port_read(0x170, 2).unwrap(), 0x5A5A);
            }
            assert_eq!(restored.device().save(), b.device().save());
            sense(&mut restored, [3, 0x11, 0]);
        }
    }
    struct MultiplexedQ {
        adr: u8,
    }
    impl CdMedia for MultiplexedQ {
        fn name(&self) -> &str {
            "generated-audio.ccd"
        }
        fn sha256(&self) -> [u8; 32] {
            [self.adr; 32]
        }
        fn tracks(&self) -> &[CdTrack] {
            &[CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x10,
            }]
        }
        fn sector_count(&self) -> u32 {
            200
        }
        fn read_cooked(&self, _: u32) -> Result<[u8; 2048], CdReadError> {
            Err(CdReadError::IllegalMode)
        }
        fn read_raw(&self, _: u32) -> Result<[u8; 2352], CdReadError> {
            Ok([0; 2352])
        }
        fn subchannel(&self, lba: u32) -> Result<Option<[u8; 96]>, CdReadError> {
            let mut packed = [0; 96];
            let q = if lba == 0 {
                [1, 9, 0, 0, 0, 9, 0, 0, 2, 0x10, 0xFE, 0xDC]
            } else {
                [
                    self.adr, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xAB, 0xCD,
                ]
            };
            packed[12..24].copy_from_slice(&q);
            Ok(Some(packed))
        }
    }
    fn audio_bus(adr: u8) -> MockBus {
        MockBus::new(Box::new(
            Atapi::new(0x170, 0x376, vec![Box::new(MultiplexedQ { adr })], Some(0)).unwrap(),
        ))
    }
    #[test]
    fn bulk_play_packet_changes_audio_only_at_the_final_cdb_word() {
        let mut scalar = audio_bus(1);
        let mut bulk = audio_bus(1);
        for b in [&mut scalar, &mut bulk] {
            put(b, 4, 0);
            put(b, 5, 0);
            put(b, 7, 0xA0);
        }
        let mut cdb = [0x45, 0, 0, 0, 0, 0, 0, 0, 100, 0, 0, 0];
        assert_eq!(bulk.device().port_string_limit(0x170, 2, true, 999), 6);
        for word in cdb[..10].as_chunks::<2>().0 {
            scalar
                .port_write(0x170, 2, u32::from(u16::from_le_bytes(*word)))
                .unwrap();
            scalar.tick(1);
        }
        bulk.tick(4);
        assert_eq!(
            bulk.device_mut()
                .port_string_transfer(0x170, true, &mut cdb[..10]),
            5
        );
        assert_ne!(cd(&mut bulk).audio().borrow().status(), 0x11);
        bulk.tick(1);
        assert_eq!(bulk.device().port_string_limit(0x170, 2, true, 999), 1);
        assert_eq!(
            bulk.device_mut()
                .port_string_transfer(0x170, true, &mut cdb[10..]),
            1
        );
        scalar.port_write(0x170, 2, 0).unwrap();
        assert_eq!(bulk.device().save(), scalar.device().save());
        assert_eq!(cd(&mut bulk).audio().borrow().status(), 0x11);
        assert_eq!(bulk.device().port_string_limit(0x170, 2, true, 999), 0);
    }

    fn start_audio(b: &mut MockBus) {
        packet(b, &[0x45, 0, 0, 0, 0, 0, 0, 0, 100], 0);
        b.device_mut()
            .tick(VClock(ClockDomain::from_hz(Ratio::new(75, 1)).ticks(2)));
        assert_eq!(cd(b).audio().borrow().position(), 2);
    }
    fn check_multiplexed_position(adr: u8) {
        let mut b = audio_bus(adr);
        start_audio(&mut b);
        packet(&mut b, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 16], 16);
        let data = response(&mut b);
        assert_eq!(&data[4..8], &[1, 0x10, 9, 0]);
        assert_eq!(&data[8..12], &10i32.to_be_bytes());
        assert_eq!(&data[12..16], &(-9i32).to_be_bytes());
        packet(&mut b, &[0xBE, 4, 0, 0, 0, 2, 0, 0, 1, 0, 2], 16);
        let raw = response(&mut b);
        assert_eq!(
            &raw[..12],
            &MultiplexedQ { adr }.subchannel(2).unwrap().unwrap()[12..24]
        );
    }
    #[test]
    fn fix_round_current_position_skips_catalogue_q() {
        check_multiplexed_position(2);
    }
    #[test]
    fn fix_round_current_position_skips_isrc_q() {
        check_multiplexed_position(3);
    }
    #[test]
    fn fix_round_read_cd_current_subchannel_keeps_audio_playing() {
        for selection in [1, 2] {
            let mut b = audio_bus(2);
            let cdb = [0xBE, 0, 255, 255, 255, 255, 0, 0, 1, 0, selection];
            start_audio(&mut b);
            packet(&mut b, &cdb, 8);
            let saved = b.device().save();
            let mut restored = audio_bus(2);
            restored.device_mut().restore(&saved).unwrap();
            let data = response(&mut b);
            assert_eq!(response(&mut restored), data);
            assert_eq!(
                data,
                read_sector(&MultiplexedQ { adr: 2 }, 2, 0, 1 | (selection << 4)).unwrap()
            );
            assert_eq!(cd(&mut b).audio().borrow().status(), 0x11);
            assert_eq!(cd(&mut b).audio().borrow().position(), 2);
            b.device_mut()
                .tick(VClock(ClockDomain::from_hz(Ratio::new(75, 1)).ticks(3)));
            assert_eq!(cd(&mut b).audio().borrow().position(), 3);
        }
    }
    #[test]
    fn fix_round_current_subchannel_requires_active_play() {
        let cdb = [0xBE, 0, 255, 255, 255, 255, 0, 0, 1, 0, 2];
        let mut b = audio_bus(2);
        packet(&mut b, &cdb, 16);
        sense(&mut b, [5, 0x2C, 0]);
        start_audio(&mut b);
        packet(&mut b, &[0x4B], 0);
        packet(&mut b, &cdb, 16);
        sense(&mut b, [5, 0x2C, 0]);
        assert_eq!(cd(&mut b).audio().borrow().status(), 0x12);
    }
}
