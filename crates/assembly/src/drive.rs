// SPDX-License-Identifier: AGPL-3.0-or-later
//! Drive configuration (§7.7).

use std::path::PathBuf;

use crate::device::DeviceId;
use crate::image::ImageSource;

/// The cylinders/heads/sectors geometry of a floppy disk (§7.7).
///
/// A drive's [`DriveKind::Floppy`] geometry names its drive type; the media it
/// takes are [`FloppyGeometry::accepted_media`]: its own format, plus 720K
/// media in a 1.44M drive and 360K media in a 1.2M drive. A medium's format
/// follows from its image size ([`FloppyGeometry::medium_for_len`]); an image
/// the drive does not take is a [`crate::ConfigError`]. The four standard PC
/// formats are provided as constructors.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FloppyGeometry {
    /// Cylinders (tracks per side).
    pub cylinders: u32,
    /// Heads (sides).
    pub heads: u32,
    /// Sectors per track.
    pub sectors_per_track: u32,
    /// Bytes per sector. Validation accepts 512 only, matching the current FDC.
    pub bytes_per_sector: u32,
}

impl FloppyGeometry {
    /// 1.44 MB high-density 3.5": 80 × 2 × 18 × 512.
    pub const HD_1_44: Self = Self::chs(80, 2, 18);
    /// 1.2 MB high-density 5.25": 80 × 2 × 15 × 512.
    pub const HD_1_2: Self = Self::chs(80, 2, 15);
    /// 720 KB double-density 3.5": 80 × 2 × 9 × 512.
    pub const DD_720K: Self = Self::chs(80, 2, 9);
    /// 360 KB double-density 5.25": 40 × 2 × 9 × 512.
    pub const DD_360K: Self = Self::chs(40, 2, 9);

    /// A geometry with the standard 512-byte sector.
    const fn chs(cylinders: u32, heads: u32, sectors_per_track: u32) -> Self {
        Self {
            cylinders,
            heads,
            sectors_per_track,
            bytes_per_sector: 512,
        }
    }

    /// The exact backing-image size this geometry implies, in bytes.
    pub fn image_bytes(&self) -> u64 {
        u64::from(self.cylinders)
            * u64::from(self.heads)
            * u64::from(self.sectors_per_track)
            * u64::from(self.bytes_per_sector)
    }

    /// The floppy controller's geometry type for this CHS shape (the controller
    /// fixes 512-byte sectors).
    pub fn to_device(&self) -> devices::FloppyGeometry {
        devices::FloppyGeometry {
            cylinders: self.cylinders,
            heads: self.heads,
            sectors_per_track: self.sectors_per_track,
        }
    }

    /// The controller's drive type for a drive of this geometry.
    pub fn drive_type(&self) -> devices::DriveType {
        devices::DriveType::new(self.to_device())
    }

    /// The media a drive of this type takes, its own format first. The floppy
    /// controller owns the rule and its citations ([`devices::DriveType`]).
    pub fn accepted_media(&self) -> Vec<Self> {
        std::iter::once(*self)
            .chain(
                self.drive_type().media().skip(1).map(|medium| {
                    Self::chs(medium.cylinders, medium.heads, medium.sectors_per_track)
                }),
            )
            .collect()
    }

    /// The medium a drive of this type takes whose raw image is `len` bytes.
    pub fn medium_for_len(&self, len: u64) -> Option<Self> {
        self.accepted_media()
            .into_iter()
            .find(|medium| medium.image_bytes() == len)
    }
}

/// The cylinders/heads/sectors geometry of a fixed disk (§7.7).
///
/// The same CHS shape as a floppy but without fixed presets — a hard disk's
/// geometry is per-image. [`HardDiskGeometry::image_bytes`] gives the size a
/// matching image must have.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HardDiskGeometry {
    /// Cylinders.
    pub cylinders: u32,
    /// Heads.
    pub heads: u32,
    /// Sectors per track.
    pub sectors_per_track: u32,
    /// Bytes per sector.
    pub bytes_per_sector: u32,
}

impl HardDiskGeometry {
    /// The exact backing-image size this geometry implies, in bytes.
    pub fn image_bytes(&self) -> u64 {
        u64::from(self.cylinders)
            * u64::from(self.heads)
            * u64::from(self.sectors_per_track)
            * u64::from(self.bytes_per_sector)
    }
}

/// Floppy, fixed disk or ATAPI CD-ROM hardware (§7.7).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DriveKind {
    /// Removable read-only CD medium with 2048-byte cooked sectors.
    AtapiCdrom,
    /// A removable floppy disk.
    Floppy {
        /// The floppy's geometry.
        geometry: FloppyGeometry,
    },
    /// A fixed (hard) disk.
    ///
    /// Binds to an ATA channel's master (unit 0) or slave (unit 1).
    /// An FDC cannot serve this kind.
    HardDisk {
        /// The disk's geometry.
        geometry: HardDiskGeometry,
    },
}

impl DriveKind {
    /// The fixed geometry's image size, or zero for variable-capacity CD media.
    pub fn image_bytes(&self) -> u64 {
        match self {
            DriveKind::Floppy { geometry } => geometry.image_bytes(),
            DriveKind::HardDisk { geometry } => geometry.image_bytes(),
            DriveKind::AtapiCdrom => 0,
        }
    }

    /// Check that an image of `actual` bytes fits this drive: a fixed disk
    /// needs its geometry's exact size, a floppy drive any medium it takes.
    /// The error names the floppy drive type and the media it takes.
    pub fn check_image_len(
        &self,
        drive_index: usize,
        actual: u64,
    ) -> Result<(), crate::ConfigError> {
        let fits = match self {
            DriveKind::Floppy { geometry } => geometry.medium_for_len(actual).is_some(),
            DriveKind::HardDisk { geometry } => geometry.image_bytes() == actual,
            DriveKind::AtapiCdrom => {
                actual > 0 && actual.is_multiple_of(2048) && actual / 2048 <= u64::from(u32::MAX)
            }
        };
        if fits {
            return Ok(());
        }
        Err(crate::ConfigError::ImageGeometryMismatch {
            drive_index,
            expected: self.image_bytes(),
            actual,
            drive_type: match self {
                DriveKind::Floppy { geometry } => crate::descriptors::floppy_type_name(*geometry),
                DriveKind::HardDisk { .. } | DriveKind::AtapiCdrom => None,
            },
        })
    }
}

/// One drive attached to a disk controller (§7.7).
///
/// Drives live once, at the top level of a [`crate::MachineConfig`], and bind to
/// a named `controller` and its `unit` — there is no second drive list inside the
/// controller's own config. The backing `image` must match the geometry's size
/// when that size is known ([`ImageSource::known_len`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveConfig {
    /// Optional removable-media catalogue; replaces the legacy image/write fields.
    pub media: Option<FloppyMediaList>,
    /// Drive hardware; floppy and hard disks carry their geometry.
    pub kind: DriveKind,
    /// Where the drive's contents come from.
    pub image: ImageSource,
    /// Expected SHA-256 of a file source, checked on the bytes mounted by assembly.
    /// Inline and blank sources do not require a second integrity check.
    pub expected_sha256: Option<[u8; 32]>,
    /// The stable role of the controller serving this medium.
    pub controller: DeviceId,
    /// The drive-select unit on that controller (0 or 1 on the standard FDC).
    pub unit: u8,
    /// Whether guest writes are volatile, protected or journaled.
    pub write: WriteMode,
}

/// Guest write policy for mounted media (see `backlog/docs/design/machine-config.md`
/// §Drive binding and write mode). The original host image is always immutable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WriteMode {
    /// Guest writes update only the in-memory image, the existing default.
    #[default]
    Volatile,
    /// Guest writes report the controller's existing not-writable status and
    /// leave the mounted image unchanged.
    ReadOnly,
    /// Persist complete commands in an explicitly selected journal.
    Journal {
        /// Journal output, relative to the process working directory.
        path: PathBuf,
        /// Positive closed-generation retention count, reserved for retention.
        keep_generations: u32,
    },
}

impl WriteMode {
    /// Shared default number of closed generations retained by media journals.
    pub const DEFAULT_KEEP_GENERATIONS: u32 = 10;

    /// Select a journal with the default ten closed generations.
    pub fn journal(path: impl Into<PathBuf>) -> Self {
        Self::Journal {
            path: path.into(),
            keep_generations: Self::DEFAULT_KEEP_GENERATIONS,
        }
    }
}

/// Ordered removable media and power-on door state (machine-files.md § Drives).
/// Floppies and readonly CD-ROMs share the same catalogue shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FloppyMediaList {
    /// Each image must be a medium the drive type takes; entries may differ.
    pub entries: Vec<FloppyMedium>,
    /// Start without a disk. The change line still starts clear.
    pub empty: bool,
    /// The entry in the drive at power-on unless `empty`: the first, `0`,
    /// for a machine file. A host that restarts a machine with another disk
    /// in the drive names it here, so the guest sees that disk from
    /// power-on with the change line clear, exactly as it sees the first.
    pub inserted: usize,
}

/// One immutable base and its independent overlay policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FloppyMedium {
    /// Source of the immutable base bytes.
    pub image: ImageSource,
    /// Optional expected digest, verified on the bytes actually mounted.
    /// Optical catalogue entries defer this check until their first insertion.
    pub expected_sha256: Option<[u8; 32]>,
    /// Guest write policy for this medium.
    pub write: WriteMode,
    /// Display name, normally the source file name (never a host path).
    pub name: String,
}

impl DriveConfig {
    pub fn with_medium(&self, medium: &FloppyMedium) -> Self {
        Self {
            media: None,
            image: medium.image.clone(),
            expected_sha256: medium.expected_sha256,
            write: medium.write.clone(),
            kind: self.kind,
            controller: self.controller,
            unit: self.unit,
        }
    }
}
