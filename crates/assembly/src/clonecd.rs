// SPDX-License-Identifier: AGPL-3.0-or-later
//! Immutable CloneCD CCD/IMG/SUB media. GNU ccd2cue manual, Appendix B
//! defines the descriptor; ECMA-130 §14 and Annex A define the integrity codes.
//! MMC-2 §4.2.2.7, Tables 13–15 define XA EDC/ECC coverage.
//! Subchannels follow ECMA-130 §22, packed as twelve bytes per P–W channel.
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.

use crate::{ConfigError, Mount};
use devices::atapi::{sector, CdMedia, CdReadError, CdSectorError, CdSectorKind, CdTrack};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    path::Path,
    rc::Rc,
};
use unemu_core_api::ContentReader;

type Section = BTreeMap<String, i32>;

#[derive(Clone, Debug)]
struct Track {
    toc: CdTrack,
    mode: CdSectorKind,
    index0: u32,
}
#[derive(Debug)]
struct Layout {
    tracks: Vec<Track>,
    sectors: u32,
}
fn parse(text: &str) -> Result<Layout, String> {
    let mut sections = BTreeMap::<String, Section>::new();
    let mut current = String::new();
    for (line, text) in text.lines().enumerate() {
        let text = text.trim().trim_start_matches('\u{feff}');
        if text.is_empty() || text.starts_with(';') {
            continue;
        }
        if text.starts_with('[') && text.ends_with(']') {
            current = text[1..text.len() - 1].to_ascii_uppercase();
            if sections.insert(current.clone(), BTreeMap::new()).is_some() {
                return Err(format!("CCD line {}: duplicate section", line + 1));
            }
            continue;
        }
        let (key, value) = text
            .split_once('=')
            .ok_or_else(|| format!("CCD line {}: expected key=value", line + 1))?;
        let key = key.trim().to_ascii_uppercase();
        // CD-Text and catalogue strings do not affect sector addressing.
        if current == "CDTEXT" || key == "CATALOG" {
            continue;
        }
        let value = value.trim();
        let number = if let Some(hex) = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
        {
            i32::from_str_radix(hex, 16)
        } else {
            value.parse()
        }
        .map_err(|_| format!("CCD line {}: invalid integer", line + 1))?;
        let section = sections
            .get_mut(&current)
            .ok_or("CCD property outside section")?;
        if section.insert(key, number).is_some() {
            return Err(format!("CCD line {}: duplicate property", line + 1));
        }
    }
    let section = |name: &str| {
        sections
            .get(name)
            .ok_or_else(|| format!("CCD missing [{name}]"))
    };
    let required = |s: &Section, key: &str| {
        s.get(key)
            .copied()
            .ok_or_else(|| format!("CCD missing {key}"))
    };
    if !matches!(required(section("CLONECD")?, "VERSION")?, 2 | 3) {
        return Err("unsupported CloneCD version".into());
    }
    let disc = section("DISC")?;
    if required(disc, "SESSIONS")? != 1 {
        return Err("CloneCD currently requires one session".into());
    }
    if disc.get("DATATRACKSSCRAMBLED").copied().unwrap_or(0) != 0 {
        return Err("scrambled CloneCD data is unsupported".into());
    }
    let session = section("SESSION 1")?;
    if session
        .get("PREGAPMODE")
        .is_some_and(|v| !(0..=2).contains(v))
        || session
            .get("PREGAPSUBC")
            .is_some_and(|v| !(0..=1).contains(v))
    {
        return Err("invalid CloneCD session pregap".into());
    }
    let count = required(disc, "TOCENTRIES")?;
    if !(4..=102).contains(&count) {
        return Err("invalid CloneCD TOC count".into());
    }
    let mut toc = BTreeMap::new();
    let (mut first, mut last, mut leadout) = (None, None, None);
    for n in 0..count {
        let entry = section(&format!("ENTRY {n}"))?;
        if required(entry, "SESSION")? != 1 {
            return Err("invalid CloneCD TOC session".into());
        }
        let point = required(entry, "POINT")?;
        let adr = required(entry, "ADR")?;
        let control = required(entry, "CONTROL")?;
        if adr != 1 || !(0..=15).contains(&control) {
            return Err("invalid CloneCD TOC ADR/control".into());
        }
        let pmin = required(entry, "PMIN")?;
        let psec = required(entry, "PSEC")?;
        let pframe = required(entry, "PFRAME")?;
        let plba = required(entry, "PLBA")?;
        if !(0..100).contains(&pmin) || !(0..60).contains(&psec) || !(0..75).contains(&pframe) {
            return Err("invalid CloneCD TOC MSF".into());
        }
        match point {
            0xA0 => {
                if first.replace(pmin).is_some() {
                    return Err("duplicate TOC A0".into());
                }
            }
            0xA1 => {
                if last.replace(pmin).is_some() {
                    return Err("duplicate TOC A1".into());
                }
            }
            1..=99 | 0xA2 => {
                if (pmin * 60 + psec) * 75 + pframe - 150 != plba || plba < 0 {
                    return Err("CloneCD TOC MSF/PLBA mismatch".into());
                }
                if point == 0xA2 {
                    if leadout.replace(plba as u32).is_some() {
                        return Err("duplicate TOC A2".into());
                    }
                } else if toc
                    .insert(point, (plba as u32, ((adr << 4) | control) as u8))
                    .is_some()
                {
                    return Err("duplicate CloneCD track".into());
                }
            }
            _ => return Err("unsupported CloneCD TOC point".into()),
        }
    }
    let first = first.ok_or("missing TOC A0")?;
    let last = last.ok_or("missing TOC A1")?;
    let sectors = leadout.ok_or("missing TOC A2")?;
    if first != 1 || !(1..=99).contains(&last) || toc.len() != last as usize || sectors == 0 {
        return Err("invalid CloneCD track range".into());
    }
    let mut tracks: Vec<Track> = Vec::new();
    for n in first..=last {
        let track = section(&format!("TRACK {n}"))?;
        let (start_lba, control_adr) = *toc.get(&n).ok_or("missing track TOC")?;
        let mode = match required(track, "MODE")? {
            0 if control_adr & 4 == 0 => CdSectorKind::Audio,
            1 if control_adr & 4 != 0 => CdSectorKind::Mode1,
            2 if control_adr & 4 != 0 => CdSectorKind::Mode2,
            _ => return Err("invalid CloneCD track mode/control".into()),
        };
        if required(track, "INDEX 1")? != start_lba as i32 {
            return Err("CloneCD INDEX 1/TOC mismatch".into());
        }
        let index0 = track.get("INDEX 0").copied().unwrap_or(start_lba as i32);
        // A first-track lead-in index is outside IMG, whose byte zero is LBA 0.
        let index0 = if n == 1 && (-150..0).contains(&index0) {
            0
        } else {
            index0
        };
        if index0 < 0
            || index0 as u32 > start_lba
            || start_lba >= sectors
            || tracks
                .last()
                .is_some_and(|t| t.toc.start_lba >= index0 as u32)
            || (n == 1 && start_lba != 0)
        {
            return Err("overlapping or out-of-range CloneCD indices".into());
        }
        if track
            .keys()
            .any(|k| k.starts_with("INDEX ") && k != "INDEX 0" && k != "INDEX 1")
        {
            return Err("CloneCD indices above 1 are unsupported".into());
        }
        tracks.push(Track {
            toc: CdTrack {
                number: n as u8,
                start_lba,
                control_adr,
            },
            mode,
            index0: index0 as u32,
        });
    }
    if sections.keys().filter(|s| s.starts_with("ENTRY ")).count() != count as usize
        || sections.keys().filter(|s| s.starts_with("TRACK ")).count() != tracks.len()
    {
        return Err("CloneCD section count mismatch".into());
    }
    Ok(Layout { tracks, sectors })
}

/// Read-only raw base and optional recorded subchannels; bounded random reads.
/// Identity is SHA256(SHA256(ccd) || SHA256(img) [|| SHA256(sub)]).
#[derive(Clone)]
pub struct CloneCdMedia {
    image: Rc<dyn ContentReader>,
    sub: Option<Rc<dyn ContentReader>>,
    layout: Vec<Track>,
    tracks: Vec<CdTrack>,
    sectors: u32,
    identity: crate::cdrom::OpticalIdentity,
    name: String,
    errors: Rc<RefCell<VecDeque<(u32, bool)>>>,
}
impl std::fmt::Debug for CloneCdMedia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloneCdMedia")
            .field("tracks", &self.tracks)
            .finish_non_exhaustive()
    }
}
impl CloneCdMedia {
    /// Resolve companion keys through the mount, never through host paths.
    /// Hash all bytes in 64 KiB chunks; sector validation remains lazy.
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
        let layout = parse(std::str::from_utf8(&sheet).map_err(|e| error(path, e))?)
            .map_err(|e| error(path, e))?;
        let image_path = path.with_extension("img");
        let image = mount
            .content_reader(&image_path)
            .map_err(|e| error(&image_path, e))?;
        if image.size() != u64::from(layout.sectors) * 2352 {
            return Err(error(path, "IMG length does not match TOC leadout"));
        }
        let sub_path = path.with_extension("sub");
        let sub = mount
            .optional_content_reader(&sub_path)
            .map_err(|e| error(&sub_path, e))?;
        if sub
            .as_ref()
            .is_some_and(|s| s.size() != u64::from(layout.sectors) * 96)
        {
            return Err(error(path, "SUB length does not match IMG sector count"));
        }
        let image: Rc<dyn ContentReader> = Rc::from(image);
        let sub: Option<Rc<dyn ContentReader>> = sub.map(Rc::from);
        let identity = crate::cdrom::OpticalIdentity::new(
            std::iter::once(image.clone())
                .chain(sub.iter().cloned())
                .collect(),
            Some(Sha256::digest(&sheet).into()),
            expected,
            path.display().to_string(),
        )
        .with_mismatch_message("CloneCD SHA-256 identity mismatch");
        Ok(Self {
            image,
            sub,
            tracks: layout.tracks.iter().map(|t| t.toc).collect(),
            layout: layout.tracks,
            sectors: layout.sectors,
            identity,
            name,
            errors: Rc::default(),
        })
    }
    /// Component identities in CCD, IMG, optional SUB order for future layers.
    pub fn component_identities(&self) -> &[[u8; 32]] {
        self.identity.parts()
    }
    /// ECMA-130 §20: INDEX 0 can contain the preceding and following encoding.
    /// Recorded Q distinguishes audio from data; the sector header distinguishes
    /// Mode 1 from Mode 2. Without SUB, a data sync/header marks the transition.
    fn encoding(&self, lba: u32) -> Result<CdSectorKind, CdReadError> {
        let track = self.track(lba)?;
        if lba >= track.toc.start_lba {
            return Ok(track.mode);
        }
        let recorded_data = self
            .subchannel(lba)?
            .filter(|q| q[12] & 15 == 1)
            .map(|q| q[12] & 0x40 != 0);
        if recorded_data == Some(false) {
            return Ok(CdSectorKind::Audio);
        }
        let raw = self.read_raw(lba)?;
        if raw[0] == 0 && raw[1..11] == [255; 10] && raw[11] == 0 {
            match raw[15] {
                1 => return Ok(CdSectorKind::Mode1),
                2 => return Ok(CdSectorKind::Mode2),
                _ => {}
            }
        }
        let previous = self.layout.iter().rev().find(|t| t.toc.start_lba <= lba);
        if recorded_data != Some(true) && previous.is_some_and(|t| t.mode == CdSectorKind::Audio) {
            Ok(CdSectorKind::Audio)
        } else {
            Ok(track.mode)
        }
    }

    fn track(&self, lba: u32) -> Result<&Track, CdReadError> {
        if lba >= self.sectors {
            return Err(CdReadError::OutOfRange);
        }
        self.layout
            .iter()
            .rev()
            .find(|t| t.index0 <= lba)
            .ok_or(CdReadError::OutOfRange)
    }
}
fn error(path: &Path, e: impl std::fmt::Display) -> ConfigError {
    ConfigError::ImageRead {
        path: path.into(),
        message: e.to_string(),
    }
}
impl CdMedia for CloneCdMedia {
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
        self.sectors
    }
    fn sector_kind(&self, lba: u32) -> CdSectorKind {
        self.encoding(lba).unwrap_or(CdSectorKind::Mode1)
    }
    fn read_cd_kind(&self, lba: u32) -> Result<CdSectorKind, CdReadError> {
        let kind = self.encoding(lba)?;
        if kind == CdSectorKind::Mode2 {
            let raw = self.read_raw(lba)?;
            Ok(CdSectorKind::mode2(&std::array::from_fn(|i| raw[16 + i])))
        } else {
            Ok(kind)
        }
    }
    fn position(&self, lba: u32) -> Option<(CdTrack, u8, i32)> {
        let t = self.track(lba).ok()?;
        let relative = (i64::from(lba) - i64::from(t.toc.start_lba)) as i32;
        Some((t.toc, if relative < 0 { 0 } else { 1 }, relative))
    }
    fn read_raw(&self, lba: u32) -> Result<[u8; 2352], CdReadError> {
        if !self.identity.verified() {
            return Err(CdReadError::Unreadable);
        }
        self.track(lba)?;
        let mut raw = [0; 2352];
        self.image
            .read_at(u64::from(lba) * 2352, &mut raw)
            .map_err(|_| CdReadError::Unreadable)?;
        Ok(raw)
    }
    fn sector_error(&self, lba: u32) -> Result<Option<CdSectorError>, CdReadError> {
        if let Some((_, bad)) = self.errors.borrow().iter().find(|(n, _)| *n == lba) {
            return Ok(bad.then_some(CdSectorError::Uncorrectable));
        }
        let kind = self.encoding(lba)?;
        if kind == CdSectorKind::Audio {
            return Ok(None);
        }
        let raw = self.read_raw(lba)?;
        let valid = match kind {
            CdSectorKind::Mode1 => sector::mode1_valid(&raw),
            CdSectorKind::Mode2 => match CdSectorKind::mode2(&std::array::from_fn(|i| raw[16 + i]))
            {
                CdSectorKind::Mode2Form1 => sector::mode2_form1_valid(&raw),
                CdSectorKind::Mode2Form2 => sector::mode2_form2_valid(&raw),
                _ => true,
            },
            _ => true,
        };
        let bad = !valid;
        let mut errors = self.errors.borrow_mut();
        if errors.len() == 64 {
            errors.pop_front();
        }
        errors.push_back((lba, bad));
        Ok(bad.then_some(CdSectorError::Uncorrectable))
    }
    fn read_cooked(&self, lba: u32) -> Result<[u8; 2048], CdReadError> {
        if self.sector_error(lba)?.is_some() {
            return Err(CdReadError::Unreadable);
        }
        let raw = self.read_raw(lba)?;
        let offset = match self.encoding(lba)? {
            CdSectorKind::Mode1 => 16,
            CdSectorKind::Mode2
                if CdSectorKind::mode2(&std::array::from_fn(|i| raw[16 + i]))
                    == CdSectorKind::Mode2Form1 =>
            {
                24
            }
            _ => return Err(CdReadError::IllegalMode),
        };
        Ok(std::array::from_fn(|i| raw[offset + i]))
    }
    fn subchannel(&self, lba: u32) -> Result<Option<[u8; 96]>, CdReadError> {
        self.track(lba)?;
        let Some(sub) = &self.sub else {
            return Ok(None);
        };
        let mut packed = [0; 96];
        sub.read_at(u64::from(lba) * 96, &mut packed)
            .map_err(|_| CdReadError::Unreadable)?;
        Ok(Some(packed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiskBase, ImageBytes, JournalStore, MachineConfig, MountError};

    fn descriptor() -> String {
        let mut text = "[CloneCD]\nVersion=3\n[Disc]\nTocEntries=5\nSessions=1\nDataTracksScrambled=0\n[Session 1]\nPreGapMode=1\nPreGapSubC=0\n".to_owned();
        for (n, point, control, m, s, f, lba) in [
            (0, 0xA0, 4, 1, 0, 0, -150),
            (1, 0xA1, 0, 2, 0, 0, -150),
            (2, 0xA2, 0, 0, 2, 4, 4),
            (3, 1, 4, 0, 2, 0, 0),
            (4, 2, 0, 0, 2, 3, 3),
        ] {
            text.push_str(&format!("[Entry {n}]\nSession=1\nPoint=0x{point:X}\nADR=0x01\nControl={control}\nPMin={m}\nPSec={s}\nPFrame={f}\nPLBA={lba}\n"));
        }
        text.push_str("[TRACK 1]\nMODE=1\nINDEX 1=0\n[TRACK 2]\nMODE=0\nINDEX 0=2\nINDEX 1=3\n");
        text
    }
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
    struct Memory {
        sheet: String,
        image: Reader,
        sub: Option<Reader>,
    }
    impl Memory {
        fn new() -> Self {
            let mut raw = [0; 2352];
            raw[1..11].fill(255);
            raw[12..16].copy_from_slice(&[0, 2, 0, 1]);
            raw[16..2064].fill(0x5A);
            let edc = sector::edc(&raw[..2064]);
            raw[2064..2068].copy_from_slice(&edc.to_le_bytes());
            let ecc = sector::mode1_ecc(&raw);
            raw[2076..].copy_from_slice(&ecc);
            let mut bytes = raw.to_vec();
            raw[100] ^= 1;
            bytes.extend(raw);
            bytes.extend([0x33; 2352 * 2]);
            let reader = |bytes| Reader {
                bytes: Rc::new(bytes),
                reads: Rc::default(),
                unavailable: Rc::default(),
            };
            Self {
                sheet: descriptor(),
                image: reader(bytes),
                sub: Some(reader((0..96 * 4).map(|i| i as u8).collect())),
            }
        }
        fn open(&self) -> CloneCdMedia {
            CloneCdMedia::from_mount(self, Path::new("disc.ccd"), None, "test".into()).unwrap()
        }
    }
    impl Mount for Memory {
        fn image(&self, _: &Path) -> Result<ImageBytes, MountError> {
            Ok(ImageBytes::new(self.sheet.as_bytes().to_vec()))
        }
        fn content_reader(&self, path: &Path) -> Result<Box<dyn ContentReader>, MountError> {
            assert_eq!(path, Path::new("disc.img"));
            Ok(Box::new(self.image.clone()))
        }
        fn optional_content_reader(
            &self,
            path: &Path,
        ) -> Result<Option<Box<dyn ContentReader>>, MountError> {
            assert_eq!(path, Path::new("disc.sub"));
            Ok(self
                .sub
                .clone()
                .map(|r| Box::new(r) as Box<dyn ContentReader>))
        }
        fn disk_base(
            &self,
            _: &Path,
            _: &dyn Fn(u64) -> Result<(), ConfigError>,
        ) -> Result<DiskBase, MountError> {
            panic!("CloneCD uses arbitrary byte readers")
        }
        fn journal(&self, _: &Path) -> Result<JournalStore, MountError> {
            panic!("read-only")
        }
        fn check_outputs(&self, _: &MachineConfig) -> Result<(), ConfigError> {
            Ok(())
        }
    }
    #[test]
    fn ccd_parser_tracks_control_hex_and_stored_pregap() {
        let layout = parse(&descriptor()).unwrap();
        assert_eq!(layout.sectors, 4);
        assert_eq!(layout.tracks[0].mode, CdSectorKind::Mode1);
        assert_eq!(
            layout.tracks[1].toc,
            CdTrack {
                number: 2,
                start_lba: 3,
                control_adr: 0x10
            }
        );
        assert_eq!(layout.tracks[1].index0, 2);
        let lead_in = descriptor().replace("MODE=1\nINDEX 1=0", "MODE=1\nINDEX 0=-150\nINDEX 1=0");
        assert_eq!(parse(&lead_in).unwrap().tracks[0].index0, 0);
    }
    #[test]
    fn ccd_parser_rejects_ambiguous_or_inconsistent_layouts() {
        for (from, to) in [
            ("Version=3", "Version=5"),
            ("Sessions=1", "Sessions=2"),
            ("TocEntries=5", "TocEntries=6"),
            ("DataTracksScrambled=0", "DataTracksScrambled=1"),
            ("INDEX 1=3", "INDEX 1=2"),
            ("INDEX 0=2", "INDEX 0=-1"),
            ("PFrame=4", "PFrame=75"),
            ("PLBA=4", "PLBA=5"),
            ("MODE=0", "MODE=1"),
            ("ADR=0x01", "ADR=0x02"),
        ] {
            assert!(
                parse(&descriptor().replace(from, to)).is_err(),
                "{from} -> {to}"
            );
        }
        assert!(parse(&(descriptor() + "[TRACK 2]\nMODE=0\n")).is_err());
        assert!(parse(&descriptor().replace("MODE=0", "MODE=0\nMODE=0")).is_err());
    }
    #[test]
    fn clonecd_reinsertion_rejects_unavailable_img_or_sub_and_leaves_drive_empty() {
        let memory = Memory::new();
        let disc =
            CloneCdMedia::open_unverified(&memory, Path::new("disc.ccd"), None, "disc".into())
                .unwrap();
        let mut drive =
            devices::atapi::Atapi::new(0x170, 0x376, vec![Box::new(disc)], Some(0)).unwrap();
        for reader in [&memory.image, memory.sub.as_ref().unwrap()] {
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
    fn clonecd_catalogue_defers_img_and_sub_verification_until_insert() {
        let memory = Memory::new();
        let disc =
            CloneCdMedia::open_unverified(&memory, Path::new("disc.ccd"), None, "test".into())
                .unwrap();
        assert!(!disc.identity_verified());
        assert!(memory.image.reads.borrow().is_empty());
        assert!(memory.sub.as_ref().unwrap().reads.borrow().is_empty());
        let mut drive =
            devices::atapi::Atapi::new(0x170, 0x376, vec![Box::new(disc)], None).unwrap();
        drive.change_medium(Some(0)).unwrap();
        assert!(drive.catalogue().next().unwrap().identity_verified());
        assert_eq!(
            memory
                .image
                .reads
                .borrow()
                .iter()
                .map(|(_, n)| *n)
                .sum::<usize>(),
            memory.image.bytes.len()
        );
        assert_eq!(
            memory
                .sub
                .as_ref()
                .unwrap()
                .reads
                .borrow()
                .iter()
                .map(|(_, n)| *n)
                .sum::<usize>(),
            memory.sub.as_ref().unwrap().bytes.len()
        );
        let before = memory.image.reads.borrow().len();
        drive.change_medium(None).unwrap();
        drive.change_medium(Some(0)).unwrap();
        assert_eq!(memory.image.reads.borrow().len(), before + 1);
        assert!(drive.catalogue().next().unwrap().read_cooked(0).is_ok());
        let bad = CloneCdMedia::open_unverified(
            &memory,
            Path::new("disc.ccd"),
            Some([1; 32]),
            "test".into(),
        )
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
    fn clonecd_hashes_all_components_and_reads_errors_lazily_with_bounded_cache() {
        let memory = Memory::new();
        let disc = memory.open();
        assert!(disc.errors.borrow().is_empty());
        assert_eq!(
            memory
                .image
                .reads
                .borrow()
                .iter()
                .map(|(_, n)| *n)
                .sum::<usize>(),
            2352 * 4
        );
        assert_eq!(
            memory
                .sub
                .as_ref()
                .unwrap()
                .reads
                .borrow()
                .iter()
                .map(|(_, n)| *n)
                .sum::<usize>(),
            96 * 4
        );
        assert!(memory.image.reads.borrow().iter().all(|(_, n)| *n <= 65536));
        let mut hash = Sha256::new();
        hash.update(Sha256::digest(memory.sheet.as_bytes()));
        hash.update(Sha256::digest(memory.image.bytes.as_slice()));
        hash.update(Sha256::digest(
            memory.sub.as_ref().unwrap().bytes.as_slice(),
        ));
        assert_eq!(disc.sha256(), <[u8; 32]>::from(hash.finalize()));
        assert_eq!(disc.component_identities().len(), 3);
        assert_eq!(disc.read_cooked(0).unwrap(), [0x5A; 2048]);
        assert_eq!(disc.read_cooked(1), Err(CdReadError::Unreadable));
        let count = memory.image.reads.borrow().len();
        assert_eq!(disc.sector_error(1), Ok(Some(CdSectorError::Uncorrectable)));
        assert_eq!(count, memory.image.reads.borrow().len());
        assert_eq!(disc.read_raw(1).unwrap()[100], 0x5B);
        assert_eq!(disc.position(2).unwrap().1, 0);
        assert_eq!(disc.position(2).unwrap().2, -1);
        assert_eq!(disc.read_cooked(3), Err(CdReadError::IllegalMode));
        assert_eq!(disc.read_raw(4), Err(CdReadError::OutOfRange));
        assert_eq!(
            disc.subchannel(1).unwrap().unwrap(),
            std::array::from_fn(|i| (96 + i) as u8)
        );
        let mut changed = Memory::new();
        Rc::make_mut(&mut changed.sub.as_mut().unwrap().bytes)[95] ^= 1;
        assert!(CloneCdMedia::from_mount(
            &changed,
            Path::new("disc.ccd"),
            Some(disc.sha256()),
            "test".into()
        )
        .is_err());
        changed.sub = None;
        assert!(changed.open().subchannel(0).unwrap().is_none());
        assert_ne!(changed.open().sha256(), disc.sha256());
        Rc::make_mut(&mut changed.image.bytes).pop();
        assert!(
            CloneCdMedia::from_mount(&changed, Path::new("disc.ccd"), None, "test".into()).is_err()
        );
    }
    #[test]
    fn clonecd_checks_parity_even_with_valid_edc() {
        let mut memory = Memory::new();
        Rc::make_mut(&mut memory.image.bytes)[2076] ^= 1;
        assert_eq!(memory.open().read_cooked(0), Err(CdReadError::Unreadable));
        let mut memory = Memory::new();
        Rc::make_mut(&mut memory.sub.as_mut().unwrap().bytes).pop();
        assert!(
            CloneCdMedia::from_mount(&memory, Path::new("disc.ccd"), None, "test".into()).is_err()
        );
    }
    #[test]
    fn clonecd_large_base_hashing_stays_bounded_and_integrity_cache_evicts() {
        let mut memory = Memory::new();
        let mut sheet = descriptor().split("[Entry 4]").next().unwrap().to_owned();
        sheet = sheet
            .replace("TocEntries=5", "TocEntries=4")
            .replace("PMin=2\nPSec=0", "PMin=1\nPSec=0")
            .replace("PFrame=4\nPLBA=4", "PFrame=70\nPLBA=70");
        sheet.push_str("[TRACK 1]\nMODE=1\nINDEX 1=0\n");
        memory.sheet = sheet;
        memory.image.bytes = Rc::new(memory.image.bytes[..2352].repeat(70));
        memory.sub = None;
        let disc = memory.open();
        assert_eq!(
            memory
                .image
                .reads
                .borrow()
                .iter()
                .map(|(_, n)| *n)
                .sum::<usize>(),
            2352 * 70
        );
        assert!(memory.image.reads.borrow().iter().all(|(_, n)| *n <= 65536));
        assert!(disc.errors.borrow().is_empty());
        memory.image.reads.borrow_mut().clear();
        for lba in 0..70 {
            assert_eq!(disc.sector_error(lba), Ok(None));
        }
        assert_eq!(memory.image.reads.borrow().len(), 70);
        assert_eq!(disc.errors.borrow().len(), 64);
        assert_eq!(disc.sector_error(69), Ok(None));
        assert_eq!(memory.image.reads.borrow().len(), 70);
        assert_eq!(disc.sector_error(0), Ok(None));
        assert_eq!(memory.image.reads.borrow().len(), 71);
        assert_eq!(disc.errors.borrow().len(), 64);
    }
    #[test]
    fn clonecd_mode1_parity_matches_independent_rs_vector() {
        let mut raw = [0; 2352];
        raw[1..11].fill(255);
        raw[12..16].copy_from_slice(&[0, 2, 0, 1]);
        raw[2064..2068].copy_from_slice(&0x2B6813C5u32.to_le_bytes());
        // Independent GF(256) encoder solves both RS parity-check equations
        // for each codeword instead of using the implementation's recurrence.
        assert_eq!(
            format!("{:x}", Sha256::digest(sector::mode1_ecc(&raw))),
            "619e335e55204ce597079fd54f8df335793665dc098a41cb0c59f36185705394"
        );
    }
    fn xa_sector(form2: bool) -> [u8; 2352] {
        let mut raw = [0; 2352];
        raw[1..11].fill(255);
        raw[12..16].copy_from_slice(&[0, 2, 2, 2]);
        let sub = [1, 2, if form2 { 0x28 } else { 8 }, 0];
        raw[16..20].copy_from_slice(&sub);
        raw[20..24].copy_from_slice(&sub);
        let end = if form2 { 2348 } else { 2072 };
        raw[24..end].fill(0x6B);
        let edc = sector::edc(&raw[16..end]);
        raw[end..end + 4].copy_from_slice(&edc.to_le_bytes());
        if !form2 {
            let mut parity_input = raw;
            parity_input[12..16].fill(0);
            raw[2076..].copy_from_slice(&sector::mode1_ecc(&parity_input));
        }
        raw
    }
    fn data_second_track(memory: &mut Memory, mode: u8) {
        memory.sheet = memory
            .sheet
            .replace("Control=0\nPMin=0", "Control=4\nPMin=0")
            .replace("MODE=0", &format!("MODE={mode}"));
    }
    fn check_pregap_encoding(audio_first: bool, with_sub: bool) {
        let mut memory = Memory::new();
        memory.sheet = memory.sheet.replace("INDEX 0=2", "INDEX 0=1");
        data_second_track(&mut memory, if audio_first { 1 } else { 2 });
        let mode1: [u8; 2352] = memory.image.bytes[..2352].try_into().unwrap();
        let (first, second) = if audio_first {
            memory.sheet = memory
                .sheet
                .replace(
                    "Control=4\nPMin=0\nPSec=2\nPFrame=0",
                    "Control=0\nPMin=0\nPSec=2\nPFrame=0",
                )
                .replace("[TRACK 1]\nMODE=1", "[TRACK 1]\nMODE=0");
            (if with_sub { mode1 } else { [0x33; 2352] }, mode1)
        } else {
            (mode1, xa_sector(false))
        };
        memory.image.bytes = Rc::new([first, first, second, second].concat());
        if with_sub {
            let sub = Rc::make_mut(&mut memory.sub.as_mut().unwrap().bytes);
            for lba in 0..4 {
                sub[lba * 96 + 12] = if audio_first && lba < 2 { 1 } else { 0x41 };
            }
        } else {
            memory.sub = None;
        }
        let disc = memory.open();
        assert_eq!(disc.position(1).unwrap().0.number, 2);
        assert_eq!(disc.position(1).unwrap().1, 0);
        assert_eq!(disc.position(2).unwrap().1, 0);
        assert_eq!(
            disc.sector_kind(1),
            if audio_first {
                CdSectorKind::Audio
            } else {
                CdSectorKind::Mode1
            }
        );
        assert_eq!(
            disc.sector_kind(2),
            if audio_first {
                CdSectorKind::Mode1
            } else {
                CdSectorKind::Mode2
            }
        );
        assert_eq!(
            disc.read_cd_kind(1),
            Ok(if audio_first {
                CdSectorKind::Audio
            } else {
                CdSectorKind::Mode1
            })
        );
        assert_eq!(
            disc.read_cd_kind(2),
            Ok(if audio_first {
                CdSectorKind::Mode1
            } else {
                CdSectorKind::Mode2Form1
            })
        );
        assert_eq!(disc.sector_error(1), Ok(None));
        assert_eq!(disc.sector_error(2), Ok(None));
        assert_eq!(
            disc.read_cooked(1),
            if audio_first {
                Err(CdReadError::IllegalMode)
            } else {
                Ok([0x5A; 2048])
            }
        );
        assert_eq!(
            disc.read_cooked(2),
            Ok([if audio_first { 0x5A } else { 0x6B }; 2048])
        );
        assert_eq!(disc.read_raw(1), Ok(first));
        assert_eq!(disc.read_raw(2), Ok(second));
    }
    #[test]
    fn fix_round_pregap_audio_to_mode1_has_two_encodings() {
        for with_sub in [false, true] {
            check_pregap_encoding(true, with_sub);
        }
    }
    #[test]
    fn fix_round_pregap_mode1_to_mode2_has_two_encodings() {
        for with_sub in [false, true] {
            check_pregap_encoding(false, with_sub);
        }
    }
    #[test]
    fn fix_round_mode2_form1_edc_and_zero_header_ecc() {
        for offset in [16, 100, 2072, 2076, 2248] {
            let mut memory = Memory::new();
            data_second_track(&mut memory, 2);
            let raw = xa_sector(false);
            let mut relocated = raw;
            relocated[12..15].copy_from_slice(&[1, 2, 3]);
            Rc::make_mut(&mut memory.image.bytes)[2 * 2352..]
                .copy_from_slice(&[raw, relocated].concat());
            let disc = memory.open();
            assert_eq!(disc.read_cooked(2), Ok([0x6B; 2048]));
            assert_eq!(disc.read_cooked(3), Ok([0x6B; 2048]));
            let bytes = Rc::make_mut(&mut memory.image.bytes);
            bytes[3 * 2352 + offset] ^= 1;
            if offset < 2076 {
                if offset == 16 {
                    bytes[3 * 2352 + 20] ^= 1;
                }
                // Keep parity valid to isolate EDC coverage of subheaders/data.
                let mut parity_input: [u8; 2352] = bytes[3 * 2352..].try_into().unwrap();
                parity_input[12..16].fill(0);
                bytes[3 * 2352 + 2076..].copy_from_slice(&sector::mode1_ecc(&parity_input));
            }
            let disc = memory.open();
            assert_eq!(disc.sector_error(3), Ok(Some(CdSectorError::Uncorrectable)));
            assert_eq!(disc.read_cooked(3), Err(CdReadError::Unreadable));
            assert_eq!(disc.read_raw(3).unwrap()[offset], relocated[offset] ^ 1);
        }
    }
    #[test]
    fn fix_round_mode2_form2_optional_edc() {
        let mut memory = Memory::new();
        data_second_track(&mut memory, 2);
        let raw = xa_sector(true);
        Rc::make_mut(&mut memory.image.bytes)[2 * 2352..].copy_from_slice(&[raw, raw].concat());
        assert_eq!(memory.open().sector_error(3), Ok(None));
        Rc::make_mut(&mut memory.image.bytes)[3 * 2352 + 100] ^= 1;
        let disc = memory.open();
        assert_eq!(disc.sector_error(3), Ok(Some(CdSectorError::Uncorrectable)));
        Rc::make_mut(&mut memory.image.bytes)[3 * 2352 + 2348..].fill(0);
        let disc = memory.open();
        assert_eq!(disc.sector_error(3), Ok(None));
        assert_eq!(disc.read_cooked(3), Err(CdReadError::IllegalMode));
    }
}
