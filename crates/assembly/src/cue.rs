// SPDX-License-Identifier: AGPL-3.0-or-later
//! Immutable BIN/CUE layout and bounded sector reads. ECMA-130, §14 Sector
//! structure; SFF-8020i, READ CD and READ TOC. See
//! `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.

use crate::{ConfigError, Mount};
use devices::atapi::{CdMedia, CdReadError, CdSectorKind, CdTrack};
use sha2::{Digest, Sha256};
use std::{path::Path, rc::Rc};
use unemu_core_api::ContentReader;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Cooked,
    Mode1,
    Mode2,
    Audio,
}
impl Mode {
    fn size(self) -> u64 {
        if self == Self::Cooked {
            2048
        } else {
            2352
        }
    }
}
#[derive(Debug)]
struct Track {
    file: usize,
    mode: Mode,
    number: u8,
    index0: Option<u32>,
    index1: Option<u32>,
    pregap: Option<u32>,
    line: usize,
}
#[derive(Debug)]
struct Sheet {
    files: Vec<String>,
    tracks: Vec<Track>,
}

/// Positioned CUE diagnostic. The line and column refer to the original sheet.
#[derive(Debug, thiserror::Error)]
#[error("CUE line {line}, column {column}: {message}")]
pub struct CueError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}
fn bad(line: usize, message: impl Into<String>) -> CueError {
    CueError {
        line,
        column: 1,
        message: message.into(),
    }
}
fn time(s: &str, line: usize) -> Result<u32, CueError> {
    let parts: Vec<_> = s.split(':').map(str::parse::<u32>).collect();
    match parts.as_slice() {
        [Ok(m), Ok(s), Ok(f)] if *m < 100 && *s < 60 && *f < 75 => Ok((m * 60 + s) * 75 + f),
        _ => Err(bad(line, "expected mm:ss:ff (seconds < 60, frames < 75)")),
    }
}
fn tokens(s: &str, line: usize) -> Result<Vec<String>, CueError> {
    let mut result = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted
                .find('"')
                .ok_or_else(|| bad(line, "unterminated quoted name"))?;
            result.push(quoted[..end].to_owned());
            rest = &quoted[end + 1..];
            if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                return Err(bad(line, "expected whitespace after quoted name"));
            }
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            result.push(rest[..end].to_owned());
            rest = &rest[end..];
        }
        rest = rest.trim_start();
    }
    Ok(result)
}
fn parse(text: &str) -> Result<Sheet, CueError> {
    let mut sheet = Sheet {
        files: Vec::new(),
        tracks: Vec::new(),
    };
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let words = tokens(line, n)?;
        let w: Vec<_> = words.iter().map(String::as_str).collect();
        match w.as_slice() {
            []
            | ["REM", ..]
            | ["TITLE", ..]
            | ["PERFORMER", ..]
            | ["SONGWRITER", ..]
            | ["CATALOG", ..]
            | ["ISRC", ..] => {}
            ["FILE", name, "BINARY"] if !name.is_empty() => {
                if sheet
                    .tracks
                    .last()
                    .is_some_and(|t| t.file + 1 != sheet.files.len())
                    || (!sheet.files.is_empty() && sheet.tracks.is_empty())
                {
                    return Err(bad(n, "FILE has no tracks"));
                }
                sheet.files.push((*name).into());
            }
            ["TRACK", number, mode] => {
                let number: u8 = number.parse().map_err(|_| bad(n, "invalid track number"))?;
                if sheet.files.is_empty()
                    || usize::from(number) != sheet.tracks.len() + 1
                    || number > 99
                {
                    return Err(bad(n, "tracks must be numbered 01..99 after FILE"));
                }
                let mode = match *mode {
                    "MODE1/2048" => Mode::Cooked,
                    "MODE1/2352" => Mode::Mode1,
                    "MODE2/2352" => Mode::Mode2,
                    "AUDIO" => Mode::Audio,
                    _ => return Err(bad(n, "unsupported track mode")),
                };
                sheet.tracks.push(Track {
                    file: sheet.files.len() - 1,
                    mode,
                    number,
                    index0: None,
                    index1: None,
                    pregap: None,
                    line: n,
                });
            }
            ["INDEX", index @ ("00" | "01"), value] => {
                let t = sheet
                    .tracks
                    .last_mut()
                    .ok_or_else(|| bad(n, "INDEX before TRACK"))?;
                if t.file + 1 != sheet.files.len() {
                    return Err(bad(n, "INDEX before TRACK"));
                }
                let value = time(value, n)?;
                if *index == "00" {
                    if t.index0.is_some() || t.index1.is_some() {
                        return Err(bad(n, "duplicate or misplaced INDEX 00"));
                    }
                    t.index0 = Some(value);
                } else {
                    if t.index1.is_some() || t.index0.is_some_and(|v| v >= value) {
                        return Err(bad(n, "duplicate or unordered INDEX 01"));
                    }
                    t.index1 = Some(value);
                }
            }
            ["PREGAP", value] => {
                let t = sheet
                    .tracks
                    .last_mut()
                    .ok_or_else(|| bad(n, "PREGAP before TRACK"))?;
                if t.index0.is_some() || t.index1.is_some() || t.pregap.is_some() {
                    return Err(bad(n, "duplicate or misplaced PREGAP"));
                }
                t.pregap = Some(time(value, n)?);
            }
            _ => return Err(bad(n, "unsupported or malformed CUE statement")),
        }
    }
    if sheet.tracks.is_empty() {
        return Err(bad(1, "no tracks"));
    }
    for t in &sheet.tracks {
        if t.index1.is_none() {
            return Err(bad(t.line, "TRACK requires INDEX 01"));
        }
    }
    if sheet
        .tracks
        .last()
        .is_none_or(|t| t.file + 1 != sheet.files.len())
    {
        return Err(bad(text.lines().count(), "FILE has no tracks"));
    }
    Ok(sheet)
}

#[derive(Clone)]
struct Bin {
    source: Rc<dyn ContentReader>,
}
#[derive(Clone, Debug)]
struct Span {
    begin: u32,
    end: u32,
    track: CdTrack,
    mode: Mode,
    file: usize,
    offset: Option<u64>,
}
/// A verified CUE text and its immutable BIN readers. The identity is
/// SHA256(SHA256(cue bytes) || SHA256(bin 1) || ...), in FILE order.
/// Each BIN is hashed in full with a fixed 64 KiB buffer, then read on demand.
/// All sector content reaches the device through CdMedia, ready for a layered
/// or recorded-subchannel implementation without changing command transport.
#[derive(Clone)]
pub struct CueMedia {
    bins: Vec<Bin>,
    tracks: Vec<CdTrack>,
    spans: Vec<Span>,
    identity: crate::cdrom::OpticalIdentity,
    name: String,
}
impl std::fmt::Debug for CueMedia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CueMedia")
            .field("tracks", &self.tracks)
            .finish_non_exhaustive()
    }
}
impl CueMedia {
    /// Relative BIN names for host input/output alias checks, using the same
    /// parser as mounting so validation cannot disagree with the actual layout.
    pub fn referenced_files(text: &str) -> Result<Vec<String>, CueError> {
        Ok(parse(text)?.files)
    }
    pub fn from_mount(
        mount: &dyn Mount,
        path: &Path,
        expected: Option<[u8; 32]>,
        name: String,
    ) -> Result<Self, ConfigError> {
        let media = Self::open_unverified(mount, path, expected, name)?;
        media.identity.verify()?;
        Ok(media)
    }
    pub(crate) fn open_unverified(
        mount: &dyn Mount,
        path: &Path,
        expected: Option<[u8; 32]>,
        name: String,
    ) -> Result<Self, ConfigError> {
        let sheet = mount
            .image(path)
            .map_err(|e| error(path, e))?
            .into_parts()
            .0;
        let text = std::str::from_utf8(&sheet).map_err(|e| {
            let prefix = String::from_utf8_lossy(&sheet[..e.valid_up_to()]);
            error(
                path,
                CueError {
                    line: prefix.bytes().filter(|&b| b == b'\n').count() + 1,
                    column: prefix.rsplit('\n').next().map_or(1, |s| s.len() + 1),
                    message: e.to_string(),
                },
            )
        })?;
        let layout = parse(text).map_err(|e| error(path, e))?;
        let mut bins = Vec::new();
        for file in &layout.files {
            let bin_path = path
                .parent()
                .unwrap_or(Path::new(""))
                .join(file.replace('\\', "/"));
            let source = mount
                .content_reader(&bin_path)
                .map_err(|e| error(&bin_path, e))?;
            bins.push(Bin {
                source: Rc::from(source),
            });
        }
        let identity = crate::cdrom::OpticalIdentity::new(
            bins.iter().map(|b| b.source.clone()).collect(),
            Some(Sha256::digest(&sheet).into()),
            expected,
            path.display().to_string(),
        )
        .with_mismatch_message("CUE/BIN SHA-256 identity mismatch");
        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut lba = 0u32;
        let mut file_offset = 0u64;
        for (i, t) in layout.tracks.iter().enumerate() {
            let index1 = t
                .index1
                .ok_or_else(|| error(path, bad(t.line, "missing INDEX 01")))?;
            let begin = t.index0.unwrap_or(index1);
            let same_file = i > 0 && layout.tracks[i - 1].file == t.file;
            if !same_file {
                file_offset = u64::from(begin) * t.mode.size();
                if begin != 0 && i != 0 {
                    return Err(error(
                        path,
                        bad(t.line, "first track in each BIN must begin at frame zero"),
                    ));
                }
            }
            let next = layout.tracks.get(i + 1).filter(|n| n.file == t.file);
            let frames = if let Some(n) = next {
                n.index0
                    .or(n.index1)
                    .and_then(|v| v.checked_sub(begin))
                    .filter(|&v| v > 0)
                    .ok_or_else(|| error(path, bad(n.line, "overlapping or unordered tracks")))?
            } else {
                let remaining = bins[t.file]
                    .source
                    .size()
                    .checked_sub(file_offset)
                    .ok_or_else(|| error(path, bad(t.line, "INDEX beyond BIN")))?;
                if remaining == 0 || remaining % t.mode.size() != 0 {
                    return Err(error(
                        path,
                        bad(t.line, "BIN length is not a whole number of sectors"),
                    ));
                }
                u32::try_from(remaining / t.mode.size()).map_err(|e| error(path, e))?
            };
            let stored_gap = index1 - begin;
            if stored_gap >= frames {
                return Err(error(path, bad(t.line, "INDEX 01 beyond track end")));
            }
            // Track 1's pregap is in the lead-in, before addressable LBA zero.
            let gap = if i == 0 { 0 } else { t.pregap.unwrap_or(0) };
            let skip = if i == 0 { stored_gap } else { 0 };
            let start = lba
                .checked_add(gap)
                .and_then(|v| v.checked_add(stored_gap - skip))
                .ok_or_else(|| error(path, "disc too long"))?;
            let end = lba
                .checked_add(gap)
                .and_then(|v| v.checked_add(frames - skip))
                .filter(|&v| v < 100 * 60 * 75 - 150)
                .ok_or_else(|| error(path, bad(t.line, "disc exceeds MSF address range")))?;
            let track = CdTrack {
                number: t.number,
                start_lba: start,
                control_adr: if t.mode == Mode::Audio { 0x10 } else { 0x14 },
            };
            tracks.push(track);
            if gap != 0 {
                spans.push(Span {
                    begin: lba,
                    end: lba + gap,
                    track,
                    mode: t.mode,
                    file: t.file,
                    offset: None,
                });
            }
            spans.push(Span {
                begin: lba + gap,
                end,
                track,
                mode: t.mode,
                file: t.file,
                offset: Some(file_offset + u64::from(skip) * t.mode.size()),
            });
            file_offset = file_offset
                .checked_add(u64::from(frames) * t.mode.size())
                .ok_or_else(|| error(path, "BIN offset overflow"))?;
            if file_offset > bins[t.file].source.size() {
                return Err(error(
                    path,
                    bad(next.map_or(t.line, |n| n.line), "INDEX beyond BIN"),
                ));
            }
            lba = end;
        }
        Ok(Self {
            bins,
            tracks,
            spans,
            identity,
            name,
        })
    }
    fn span(&self, lba: u32) -> Result<&Span, CdReadError> {
        self.spans
            .iter()
            .find(|s| s.begin <= lba && lba < s.end)
            .ok_or(CdReadError::OutOfRange)
    }
    fn read(&self, span: &Span, lba: u32, within: u64, buf: &mut [u8]) -> Result<(), CdReadError> {
        if !self.identity.verified() {
            return Err(CdReadError::Unreadable);
        }
        if let Some(offset) = span.offset {
            self.bins[span.file]
                .source
                .read_at(
                    offset + u64::from(lba - span.begin) * span.mode.size() + within,
                    buf,
                )
                .map_err(|_| CdReadError::Unreadable)
        } else {
            buf.fill(0);
            Ok(())
        }
    }
    /// Per-file identities remain available for content stores and future layers.
    pub fn bin_identities(&self) -> impl Iterator<Item = [u8; 32]> + '_ {
        self.identity.parts().iter().skip(1).copied()
    }
}
fn error(path: &Path, error: impl std::fmt::Display) -> ConfigError {
    ConfigError::ImageRead {
        path: path.into(),
        message: error.to_string(),
    }
}
impl CdMedia for CueMedia {
    fn verify(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.identity.verify().map_err(|e| Box::new(e) as _)
    }
    fn identity_verified(&self) -> bool {
        self.identity.verified()
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn sha256(&self) -> [u8; 32] {
        self.identity.digest()
    }
    fn tracks(&self) -> &[CdTrack] {
        &self.tracks
    }
    fn sector_count(&self) -> u32 {
        self.spans.last().map_or(0, |s| s.end)
    }
    fn sector_kind(&self, lba: u32) -> CdSectorKind {
        match self.span(lba).map(|s| s.mode) {
            Ok(Mode::Audio) => CdSectorKind::Audio,
            Ok(Mode::Mode2) => CdSectorKind::Mode2,
            _ => CdSectorKind::Mode1,
        }
    }
    fn read_cd_kind(&self, lba: u32) -> Result<CdSectorKind, CdReadError> {
        let span = self.span(lba)?;
        if span.mode != Mode::Mode2 {
            return Ok(self.sector_kind(lba));
        }
        let mut subheader = [0; 8];
        self.read(span, lba, 16, &mut subheader)?;
        Ok(CdSectorKind::mode2(&subheader))
    }
    fn position(&self, lba: u32) -> Option<(CdTrack, u8, i32)> {
        let s = self.span(lba).ok()?;
        let relative = (i64::from(lba) - i64::from(s.track.start_lba)) as i32;
        Some((s.track, if relative < 0 { 0 } else { 1 }, relative))
    }
    fn read_cooked(&self, lba: u32) -> Result<[u8; 2048], CdReadError> {
        let s = self.span(lba)?;
        let offset = match s.mode {
            Mode::Cooked => 0,
            Mode::Mode1 => 16,
            Mode::Mode2 => {
                let mut sub = [0; 8];
                self.read(s, lba, 16, &mut sub)?;
                if sub[..4] != sub[4..] || sub[2] & 0x20 != 0 {
                    return Err(CdReadError::IllegalMode);
                }
                24
            }
            Mode::Audio => return Err(CdReadError::IllegalMode),
        };
        let mut data = [0; 2048];
        self.read(s, lba, offset, &mut data)?;
        Ok(data)
    }
    fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
        let s = self.span(lba)?;
        if s.mode == Mode::Cooked {
            return Err(CdReadError::IllegalMode);
        }
        let mut data = [0; 2352];
        self.read(s, lba, 0, &mut data)?;
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImageBytes, JournalStore, MachineConfig, MountError};
    use std::{cell::RefCell, collections::BTreeMap};
    #[derive(Clone)]
    struct Reader {
        bytes: Rc<Vec<u8>>,
        reads: Rc<RefCell<Vec<(u64, usize)>>>,
        unavailable: Rc<std::cell::Cell<bool>>,
    }
    impl ContentReader for Reader {
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
            if !buf.is_empty() && self.unavailable.get() {
                return Err(unemu_core_api::Error::new(
                    unemu_core_api::ErrorKind::Storage,
                    "optical reader unavailable",
                ));
            }
            self.reads.borrow_mut().push((offset, buf.len()));
            buf.copy_from_slice(&self.bytes[offset as usize..offset as usize + buf.len()]);
            Ok(())
        }
    }
    struct MemoryMount {
        cue: Vec<u8>,
        bins: BTreeMap<String, Reader>,
    }
    impl MemoryMount {
        fn new(cue: &str, bins: &[(&str, Vec<u8>)]) -> Self {
            Self {
                cue: cue.as_bytes().to_vec(),
                bins: bins
                    .iter()
                    .map(|(n, b)| {
                        (
                            (*n).to_owned(),
                            Reader {
                                bytes: Rc::new(b.clone()),
                                reads: Rc::default(),
                                unavailable: Rc::default(),
                            },
                        )
                    })
                    .collect(),
            }
        }
        fn disc(&self) -> CueMedia {
            CueMedia::from_mount(self, Path::new("disc.cue"), None, "generated".into()).unwrap()
        }
    }
    impl Mount for MemoryMount {
        fn image(&self, _: &Path) -> Result<ImageBytes, MountError> {
            Ok(ImageBytes::new(self.cue.clone()))
        }
        fn content_reader(&self, path: &Path) -> Result<Box<dyn ContentReader>, MountError> {
            Ok(Box::new(self.bins[path.to_str().unwrap()].clone()))
        }
        fn disk_base(
            &self,
            _: &Path,
            _: &dyn Fn(u64) -> Result<(), ConfigError>,
        ) -> Result<crate::DiskBase, MountError> {
            panic!("raw BIN is not a disk base")
        }
        fn journal(&self, _: &Path) -> Result<JournalStore, MountError> {
            panic!("CD is read-only")
        }
        fn check_outputs(&self, _: &MachineConfig) -> Result<(), ConfigError> {
            Ok(())
        }
    }
    fn raw_sector(mode: u8, value: u8) -> Vec<u8> {
        let mut raw = vec![0xCC; 2352];
        raw[..12].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0]);
        raw[12..16].copy_from_slice(&[0, 2, 0, mode]);
        if mode == 2 {
            raw[16..24].fill(0);
        }
        let offset = if mode == 1 { 16 } else { 24 };
        raw[offset..offset + 2048].fill(value);
        raw
    }
    #[test]
    fn cue_mixed_layout_stored_and_generated_pregaps_multi_file() {
        let text = "FILE \"data track.bin\" BINARY\n TRACK 01 MODE1/2352\n INDEX 01 00:00:00\nFILE music.bin BINARY\n TRACK 02 AUDIO\n PREGAP 00:00:02\n INDEX 00 00:00:00\n INDEX 01 00:00:01\n TRACK 03 AUDIO\n INDEX 01 00:00:03\n";
        let data = raw_sector(1, 0x5A);
        let music: Vec<_> = (0..5).flat_map(|i| vec![i; 2352]).collect();
        let mount = MemoryMount::new(
            text,
            &[("data track.bin", data.clone()), ("music.bin", music)],
        );
        let disc = mount.disc();
        assert_eq!(
            disc.tracks()
                .iter()
                .map(|t| t.start_lba)
                .collect::<Vec<_>>(),
            [0, 4, 6]
        );
        assert_eq!(disc.sector_count(), 8);
        assert_eq!(disc.read_cooked(0).unwrap(), [0x5A; 2048]);
        assert_eq!(disc.read_raw(0).unwrap().as_slice(), data);
        for lba in 1..4 {
            assert_eq!(disc.position(lba).unwrap().1, 0);
        }
        assert_eq!(disc.position(1).unwrap().2, -3);
        assert_eq!(disc.read_raw(1).unwrap(), [0; 2352]);
        assert_eq!(disc.read_raw(4).unwrap(), [1; 2352]);
        assert_eq!(disc.read_raw(6).unwrap(), [3; 2352]);
        assert_eq!(disc.read_cooked(4), Err(CdReadError::IllegalMode));
        assert_eq!(disc.read_raw(8), Err(CdReadError::OutOfRange));
    }
    #[test]
    fn cue_mixed_sector_sizes_mode2_form1_and_form2() {
        let mut bytes = vec![0x3C; 2048];
        bytes.extend(raw_sector(1, 0x5A));
        bytes.extend(raw_sector(2, 0x6B));
        let mut form2 = raw_sector(2, 0x7C);
        form2[18] = 0x20;
        form2[22] = 0x20;
        bytes.extend(form2);
        let mount = MemoryMount::new("FILE disc.bin BINARY\nTRACK 01 MODE1/2048\nINDEX 01 00:00:00\nTRACK 02 MODE1/2352\nINDEX 01 00:00:01\nTRACK 03 MODE2/2352\nINDEX 01 00:00:02\n", &[("disc.bin", bytes)]);
        let disc = mount.disc();
        assert_eq!(disc.read_cooked(0).unwrap(), [0x3C; 2048]);
        assert_eq!(disc.read_raw(0), Err(CdReadError::IllegalMode));
        assert_eq!(disc.read_cooked(1).unwrap(), [0x5A; 2048]);
        assert_eq!(disc.read_cooked(2).unwrap(), [0x6B; 2048]);
        assert_eq!(disc.read_cooked(3), Err(CdReadError::IllegalMode));
        assert_eq!(disc.sector_count(), 4);
    }
    #[test]
    fn cue_rejects_malformed_sheets_with_line_and_column() {
        for (text, line) in [
            ("FILE a.bin WAVE", 1),
            ("TRACK 01 AUDIO", 1),
            ("FILE a.bin BINARY\nTRACK 02 AUDIO", 2),
            ("FILE a.bin BINARY\nTRACK 01 MODE3/2352", 2),
            ("FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:60:00", 3),
            ("FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:75", 3),
            (
                "FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nINDEX 00 00:00:00",
                4,
            ),
            ("FILE a.bin BINARY\nTRACK 01 AUDIO", 2),
            ("FILE \"unterminated BINARY", 1),
        ] {
            let e = parse(text).unwrap_err();
            assert_eq!((e.line, e.column), (line, 1), "{text}");
        }
        for text in [
            "FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:00",
            "FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:03",
        ] {
            let mount=MemoryMount::new(text,&[("a.bin",vec![0;2352])]);
            assert!(CueMedia::from_mount(&mount,Path::new("disc.cue"),None,"test".into()).unwrap_err().to_string().contains("CUE line 4, column 1"));
        }
    }
    #[test]
    fn cue_reinsertion_rejects_each_unavailable_bin_and_leaves_drive_empty() {
        let mount = MemoryMount::new(
            "FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nFILE b.bin BINARY\nTRACK 02 AUDIO\nINDEX 01 00:00:00\n",
            &[("a.bin", vec![0; 2352]), ("b.bin", vec![0; 2352])],
        );
        let disc =
            CueMedia::open_unverified(&mount, Path::new("disc.cue"), None, "disc".into()).unwrap();
        let mut drive =
            devices::atapi::Atapi::new(0x170, 0x376, vec![Box::new(disc)], Some(0)).unwrap();
        for reader in mount.bins.values() {
            drive.change_medium(None).unwrap();
            reader.unavailable.set(true);
            assert!(matches!(
                drive.change_medium(Some(0)),
                Err(devices::atapi::CdChangeError::Verification(_))
            ));
            assert_eq!(drive.inserted(), None);
            reader.unavailable.set(false);
            drive.change_medium(Some(0)).unwrap();
        }
    }

    #[test]
    fn cue_catalogue_opens_without_bin_reads_and_verifies_only_at_insert() {
        let text = "FILE a.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nFILE b.bin BINARY\nTRACK 02 AUDIO\nINDEX 01 00:00:00\n";
        let mount = MemoryMount::new(
            text,
            &[("a.bin", vec![0; 2352]), ("b.bin", vec![0x5A; 2352])],
        );
        let disc =
            CueMedia::open_unverified(&mount, Path::new("disc.cue"), None, "test".into()).unwrap();
        assert!(!disc.identity_verified());
        assert!(mount.bins.values().all(|b| b.reads.borrow().is_empty()));
        assert_eq!(disc.read_cooked(0), Err(CdReadError::Unreadable));
        let mut drive =
            devices::atapi::Atapi::new(0x170, 0x376, vec![Box::new(disc)], None).unwrap();
        drive.change_medium(Some(0)).unwrap();
        let disc = drive.catalogue().next().unwrap();
        assert!(disc.identity_verified());
        assert_eq!(disc.tracks().len(), 2);
        for reader in mount.bins.values() {
            assert_eq!(
                reader
                    .reads
                    .borrow()
                    .iter()
                    .map(|(_, length)| *length)
                    .sum::<usize>(),
                reader.bytes.len()
            );
        }
        assert_eq!(disc.read_raw(1).unwrap(), [0x5A; 2352]);
        drive.change_medium(None).unwrap();
        let before: usize = mount.bins.values().map(|b| b.reads.borrow().len()).sum();
        drive.change_medium(Some(0)).unwrap();
        assert_eq!(
            mount
                .bins
                .values()
                .map(|b| b.reads.borrow().len())
                .sum::<usize>(),
            before + mount.bins.len()
        );
        let bad =
            CueMedia::open_unverified(&mount, Path::new("disc.cue"), Some([1; 32]), "test".into())
                .unwrap();
        let mut drive =
            devices::atapi::Atapi::new(0x170, 0x376, vec![Box::new(bad)], None).unwrap();
        let devices::atapi::CdChangeError::Verification(error) =
            drive.change_medium(Some(0)).unwrap_err()
        else {
            panic!("expected verification error")
        };
        assert!(matches!(
            *error.downcast::<ConfigError>().unwrap(),
            ConfigError::ImageRead { .. }
        ));
        assert_eq!(drive.inserted(), None);
    }

    #[test]
    fn cue_hashes_all_bytes_with_bounded_reads_and_binds_sheet_and_every_bin() {
        let text="FILE a.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nFILE b.bin BINARY\nTRACK 02 AUDIO\nINDEX 01 00:00:00\n";
        let a = vec![0xA5; 2352 * 65];
        let b = vec![0x5A; 2352 * 70];
        let mount = MemoryMount::new(text, &[("a.bin", a.clone()), ("b.bin", b.clone())]);
        let disc = mount.disc();
        let mut hash = Sha256::new();
        hash.update(Sha256::digest(text));
        hash.update(Sha256::digest(&a));
        hash.update(Sha256::digest(&b));
        assert_eq!(disc.sha256(), <[u8; 32]>::from(hash.finalize()));
        for reader in mount.bins.values() {
            let reads = reader.reads.borrow();
            assert!(reads.iter().all(|(_, n)| *n <= 65536));
            assert_eq!(
                reads.iter().map(|(_, n)| *n).sum::<usize>(),
                reader.bytes.len()
            );
            assert_eq!(
                reads.last().map(|(o, n)| *o + *n as u64),
                Some(reader.size())
            );
        }
        let mut changed = b;
        *changed.last_mut().unwrap() ^= 1;
        let altered = MemoryMount::new(text, &[("a.bin", a), ("b.bin", changed)]);
        assert!(CueMedia::from_mount(
            &altered,
            Path::new("disc.cue"),
            Some(disc.sha256()),
            "test".into()
        )
        .is_err());
        let altered_text = MemoryMount::new(
            &(text.to_owned() + "REM changed\n"),
            &[
                ("a.bin", vec![0xA5; 2352 * 65]),
                ("b.bin", vec![0x5A; 2352 * 70]),
            ],
        );
        assert_ne!(altered_text.disc().sha256(), disc.sha256());
    }
    #[test]
    fn cue_generated_tone_reaches_sb16_cd_mixer_at_exact_virtual_rate() {
        use audio::{CaptureAudioSink, Mixer};
        use device::{Device, VClock};
        let mut bytes = raw_sector(1, 0x5A);
        let tone = |frame: u64| {
            if frame % 100 < 50 {
                12000i16
            } else {
                -12000i16
            }
        };
        for frame in 0..588 * 3 {
            let value = tone(frame);
            bytes.extend_from_slice(&value.to_le_bytes());
            bytes.extend_from_slice(&(-value).to_le_bytes());
        }
        let mount=MemoryMount::new("FILE tone.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:01\n",&[("tone.bin",bytes)]);
        let drive = devices::atapi::Atapi::new(0x170, 0x376, vec![Box::new(mount.disc())], Some(0))
            .unwrap();
        let shared = drive.audio();
        let mut card = devices::Sb16::new(0x220, 1);
        let set = |card: &mut devices::Sb16, reg: u8, value: u8| {
            card.port_write(0x224, 1, reg.into()).unwrap();
            card.port_write(0x225, 1, value.into()).unwrap();
        };
        for reg in [0x36, 0x37] {
            set(&mut card, reg, 0xF8);
        }
        let source = crate::sb16_audio::connect_cd(&mut card, shared.clone());
        shared
            .borrow_mut()
            .play(Rc::new(mount.disc()), 1, 4)
            .unwrap();
        let mut mixer = Mixer::new(VClock::ZERO);
        mixer.add_source(VClock::ZERO, source);
        let mut capture = CaptureAudioSink::with_frame_limit(3000);
        let change = 10001u64;
        let mute = 20003u64;
        let end = 50000u64;
        mixer.render_until(VClock(change), &mut capture).unwrap();
        card.tick(VClock(change));
        set(&mut card, 0x36, 0xC0);
        mixer.render_until(VClock(mute), &mut capture).unwrap();
        card.tick(VClock(mute));
        set(&mut card, 0x3C, 0x19);
        mixer.render_until(VClock(end), &mut capture).unwrap();
        // Independent whole-PIT-clock reference, including boundaries inside
        // output frames and a live CD gain/mute change inside native samples.
        for (i, frame) in capture.frames().iter().enumerate() {
            let begin = (i as u64 * 4375).div_ceil(176);
            let finish = ((i as u64 + 1) * 4375).div_ceil(176);
            let mut sum = [0i64; 2];
            for at in begin..finish {
                let sample = at * 11 * 44100 / 13125000;
                if sample >= 588 * 3 || at >= mute {
                    continue;
                }
                let input = i64::from(tone(sample));
                let left = if at >= change {
                    input * 3347495 / 16777216
                } else {
                    input
                };
                sum[0] += left / 2;
                sum[1] += -input / 2;
            }
            assert_eq!(
                *frame,
                sum.map(|v| (v / (finish - begin) as i64) as i16),
                "output frame {i}"
            );
        }
        assert_eq!(capture.frame_count(), audio::completed_frames(VClock(end)));
        assert_eq!(shared.borrow().status(), 0x13);
    }
}
