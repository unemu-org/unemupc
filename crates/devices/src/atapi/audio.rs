// SPDX-License-Identifier: AGPL-3.0-or-later
//! CD-DA playback clock and analogue cable output. SFF-8020i §10.8.6 Audio
//! Control page, §10.8.8 PLAY AUDIO and §10.8.18 READ SUB-CHANNEL;
//! IEC 60908, audio encoding (44,100 signed stereo frames/s, 588 per sector).
//! See `backlog/docs/design/audio.md` § CD audio.

use super::{CdMedia, CdReadError, CdSectorKind};
use crate::sb16::Output;
use device::{
    clock::{ClockDomain, Ratio},
    VClock,
};
use std::rc::Rc;

const SAMPLE_CLOCK: ClockDomain = ClockDomain::from_hz(Ratio::new(44_100, 1));
const DEFAULT_PAGE: [u8; 14] = [4, 0, 0, 0, 0, 75, 1, 255, 2, 255, 0, 0, 0, 0];

/// Shared drive/cable endpoint. The drive owns playback even without a cable;
/// an SB16 owns the optional observer and its analogue attenuation.
pub struct CdAudio {
    now: u64,
    origin: u64,
    start: u32,
    end: u32,
    frame: u64,
    paused: u64,
    status: u8,
    error: [u8; 3],
    page: [u8; 14],
    medium: Option<Rc<dyn CdMedia>>,
    cached: Option<(u32, [u8; 2352])>,
    gain: [i64; 2],
    output: Option<Box<dyn FnMut(Output)>>,
}
impl Default for CdAudio {
    fn default() -> Self {
        Self {
            now: 0,
            origin: 0,
            start: 0,
            end: 0,
            frame: 0,
            paused: 0,
            status: 0x15,
            error: [0; 3],
            page: DEFAULT_PAGE,
            medium: None,
            cached: None,
            gain: [1i64 << 48; 2],
            output: None,
        }
    }
}
impl CdAudio {
    pub fn observe_output(&mut self, output: impl FnMut(Output) + 'static) {
        self.output = Some(Box::new(output));
    }
    fn emit(&mut self, event: Output) {
        if let Some(output) = &mut self.output {
            output(event);
        }
    }
    fn boundary(&self) -> u64 {
        self.origin
            .saturating_add(SAMPLE_CLOCK.ticks(self.frame + 1))
    }
    pub fn position(&self) -> u32 {
        let at = self.start.saturating_add((self.frame / 588) as u32);
        if self.end > self.start {
            at.min(self.end - 1)
        } else {
            at
        }
    }
    pub(super) fn seek(&mut self, lba: u32) {
        self.stop();
        self.start = lba;
        self.end = lba;
        self.frame = 0;
    }
    pub fn status(&self) -> u8 {
        self.status
    }
    pub(super) fn error(&self) -> Option<[u8; 3]> {
        (self.error != [0; 3]).then_some(self.error)
    }
    pub(super) fn take_error(&mut self) -> Option<[u8; 3]> {
        let error = self.error();
        self.error = [0; 3];
        error
    }
    fn fail(&mut self, error: [u8; 3]) {
        self.status = 0x14;
        self.error = error;
        self.emit(Output::Pause(VClock(self.now)));
    }
    pub fn acknowledge_status(&mut self) {
        if matches!(self.status, 0x13 | 0x14) {
            self.status = 0x15;
        }
    }
    pub fn page(&self, default: bool) -> [u8; 14] {
        if default {
            DEFAULT_PAGE
        } else {
            self.page
        }
    }
    pub fn changeable_page() -> [u8; 14] {
        [2, 0, 0, 0, 0, 0, 3, 255, 3, 255, 0, 0, 0, 0]
    }
    pub fn set_page(&mut self, page: &[u8]) -> bool {
        if page.len() != 14 {
            return false;
        }
        let masks = Self::changeable_page();
        if page
            .iter()
            .enumerate()
            .any(|(i, v)| (v ^ DEFAULT_PAGE[i]) & !masks[i] != 0)
        {
            return false;
        }
        self.page.copy_from_slice(page);
        if self.status == 0x11 {
            self.emit_current();
        }
        true
    }
    /// Gains include CT1745 master and CD stages; output switches mute channels.
    pub fn set_card_gain(&mut self, at: VClock, gain: [i64; 2]) {
        self.advance(at);
        self.gain = gain;
        if self.status == 0x11 {
            self.emit_current();
        }
    }
    pub fn reset(&mut self) {
        self.stop();
        self.page = DEFAULT_PAGE;
        self.error = [0; 3];
        self.start = 0;
        self.end = 0;
        self.frame = 0;
    }
    pub fn stop(&mut self) {
        self.status = 0x15;
        self.medium = None;
        self.cached = None;
        self.emit(Output::Pause(VClock(self.now)));
    }
    pub fn play(
        &mut self,
        medium: Rc<dyn CdMedia>,
        start: u32,
        end: u32,
    ) -> Result<(), CdReadError> {
        if start > end || end > medium.sector_count() {
            return Err(CdReadError::OutOfRange);
        }
        if start == end {
            self.stop();
            return Ok(());
        }
        if medium.sector_kind(start) != CdSectorKind::Audio {
            return Err(CdReadError::IllegalMode);
        }
        self.start = start;
        self.end = end;
        self.origin = self.now;
        self.frame = 0;
        self.status = 0x11;
        self.error = [0; 3];
        self.medium = Some(medium);
        self.cached = None;
        self.emit_current();
        Ok(())
    }
    /// SFF-8020i §10.8.9: FF:FF:FF changes the endpoint without restarting
    /// the held sample or shifting the playback clock's fractional phase.
    pub(super) fn change_end(&mut self, end: u32) -> Result<(), CdReadError> {
        let position = self.position();
        if end < position || self.medium.as_ref().is_none_or(|m| end > m.sector_count()) {
            return Err(CdReadError::OutOfRange);
        }
        if end == position {
            self.stop();
        } else {
            self.end = end;
        }
        Ok(())
    }
    pub fn pause_resume(&mut self, resume: bool) -> bool {
        match (self.status, resume) {
            (0x11, false) => {
                self.paused = self.now;
                self.status = 0x12;
                self.emit(Output::Pause(VClock(self.now)));
            }
            (0x12, true) => {
                self.origin = self.origin.saturating_add(self.now - self.paused);
                self.status = 0x11;
                self.emit_current();
            }
            (0x11, true) | (0x12, false) => {}
            _ => return false,
        }
        true
    }
    fn emit_current(&mut self) {
        if self.output.is_none() {
            return;
        }
        let lba = self.position();
        if self.cached.as_ref().is_none_or(|(at, _)| *at != lba) {
            let raw = self
                .medium
                .as_ref()
                .ok_or(CdReadError::Unreadable)
                .and_then(|m| {
                    if m.sector_kind(lba) != CdSectorKind::Audio {
                        Err(CdReadError::IllegalMode)
                    } else {
                        m.read_raw(lba)
                    }
                });
            match raw {
                Ok(raw) => self.cached = Some((lba, raw)),
                Err(CdReadError::IllegalMode) => {
                    self.fail([5, 0x63, 0]);
                    return;
                }
                Err(_) => {
                    self.fail([3, 0x11, 0]);
                    return;
                }
            }
        }
        let Some((_, raw)) = &self.cached else {
            return;
        };
        let offset = (self.frame % 588) as usize * 4;
        // BINARY CD-DA samples are little endian; WAVE/AIFF FILE types are refused.
        let input = [
            i16::from_le_bytes([raw[offset], raw[offset + 1]]),
            i16::from_le_bytes([raw[offset + 2], raw[offset + 3]]),
        ];
        let pcm = std::array::from_fn(|ch| {
            let selected: i32 = (0..2)
                .filter(|i| self.page[6 + ch * 2] & (1 << i) != 0)
                .map(|i| i32::from(input[i]))
                .sum();
            let level = selected.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            (i128::from(level) * i128::from(self.page[7 + ch * 2]) * i128::from(self.gain[ch])
                / (255i128 << 48)) as i16
        });
        self.emit(Output::Frame {
            at: VClock(self.now),
            numerator: self.boundary().saturating_sub(self.now).max(1),
            denominator: 1,
            pcm,
        });
    }
    /// SFF-8020i §10.8.8 and §10.8.6 Audio Control: track crossings use
    /// the current SOTC and actual sector metadata, including INDEX 00.
    /// Without a cable, visit sector boundaries without constructing PCM.
    pub fn advance(&mut self, until: VClock) {
        if until.0 < self.now {
            return;
        }
        if self.status == 0x11 {
            let end_frame = u64::from(self.end - self.start) * 588;
            let target = SAMPLE_CLOCK
                .edges_at(VClock(until.0 - self.origin))
                .min(u128::from(end_frame)) as u64;
            while self.status == 0x11 && self.frame < target {
                let next = if self.output.is_some() {
                    self.frame + 1
                } else {
                    ((self.frame / 588 + 1) * 588).min(target)
                };
                self.now = self.origin.saturating_add(SAMPLE_CLOCK.ticks(next));
                self.frame = next;
                if self.frame == end_frame {
                    self.status = 0x13;
                    self.emit(Output::Pause(VClock(self.now)));
                } else {
                    if self.frame.is_multiple_of(588) {
                        let lba = self.start + (self.frame / 588) as u32;
                        if let Some(m) = &self.medium {
                            let crossing = m.position(lba).map(|p| p.0.number)
                                != m.position(lba - 1).map(|p| p.0.number);
                            if self.page[0] & 2 != 0 && crossing {
                                self.status = 0x13;
                                self.emit(Output::Pause(VClock(self.now)));
                                break;
                            }
                            if m.sector_kind(lba) != CdSectorKind::Audio {
                                self.fail([5, 0x63, 0]);
                                break;
                            }
                        }
                    }
                    self.emit_current();
                }
            }
        }
        self.now = until.0;
    }
    pub(super) fn save(&self) -> Vec<u8> {
        let mut bytes = vec![self.status];
        bytes.extend_from_slice(&self.page);
        for v in [
            self.now,
            self.origin,
            u64::from(self.start),
            u64::from(self.end),
            self.frame,
            self.paused,
        ] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.extend_from_slice(&self.error);
        bytes
    }
    pub(super) fn restore(&mut self, bytes: &[u8], medium: Option<Rc<dyn CdMedia>>) -> bool {
        if !matches!(bytes.len(), 63 | 66) {
            return false;
        }
        let v: Vec<_> = bytes[15..63]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| u64::from_le_bytes(*b))
            .collect();
        let masks = Self::changeable_page();
        if !matches!(bytes[0], 0x11..=0x15)
            || bytes[1..15]
                .iter()
                .enumerate()
                .any(|(i, b)| (b ^ DEFAULT_PAGE[i]) & !masks[i] != 0)
            || v[1] > v[0]
            || v[2] > v[3]
            || v[3] > u64::from(u32::MAX)
            || medium
                .as_ref()
                .is_some_and(|m| v[3] > u64::from(m.sector_count()))
            || v[4] > (v[3] - v[2]) * 588
            || (bytes[0] == 0x12 && v[5] > v[0])
            || (matches!(bytes[0], 0x11 | 0x12)
                && (v[2] == v[3]
                    || medium.as_ref().is_none_or(|m| {
                        m.sector_kind((v[2] + v[4] / 588) as u32) != CdSectorKind::Audio
                    })))
        {
            return false;
        }
        let error = if bytes.len() == 66 {
            [bytes[63], bytes[64], bytes[65]]
        } else {
            [0; 3]
        };
        if !matches!(error, [0, 0, 0] | [5, 0x63, 0] | [3, 0x11, 0]) {
            return false;
        }
        self.error = error;
        self.status = bytes[0];
        self.page.copy_from_slice(&bytes[1..15]);
        self.now = v[0];
        self.origin = v[1];
        self.start = v[2] as u32;
        self.end = v[3] as u32;
        self.frame = v[4];
        self.paused = v[5];
        self.medium = medium;
        self.cached = None;
        if self.status == 0x11 {
            self.emit_current();
        } else {
            self.emit(Output::Pause(VClock(self.now)));
        }
        true
    }
}
