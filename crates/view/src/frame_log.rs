// SPDX-License-Identifier: AGPL-3.0-or-later
//! Optional host-side frame diagnostics for the PC window. No guest content is
//! serialized; see backlog/docs/commands.md § Viewing a machine.

use machine_view::{
    presentation::Presentation,
    threaded::{PictureUpdate, PublishedPicture as Picture},
};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    time::Duration,
};
use unemu_core_api::{Rate, Ticks};

#[derive(Clone, Copy, Default)]
struct Metadata {
    virtual_time: Option<Ticks>,
    present_at: Option<Duration>,
    skipped: u32,
}

pub struct FrameLog {
    writer: BufWriter<File>,
    selected: Metadata,
    presented: Option<Picture>,
    next_flush: Duration,
}

impl FrameLog {
    pub fn create(path: &Path) -> io::Result<Self> {
        Ok(Self {
            writer: BufWriter::new(File::create(path)?),
            selected: Metadata::default(),
            presented: None,
            next_flush: Duration::from_secs(1),
        })
    }

    pub fn header(&mut self, clock: Rate, period: Duration) -> io::Result<()> {
        write_header(&mut self.writer, clock, period)
    }

    pub fn take(
        &mut self,
        presentation: &Presentation,
        now: Duration,
        speed_percent: Option<u64>,
    ) -> io::Result<()> {
        let picture = match &presentation.picture {
            PictureUpdate::Keep => return Ok(()),
            PictureUpdate::Replace(picture) => Some(picture),
            PictureUpdate::Clear => None,
        };
        self.selected = Metadata {
            virtual_time: presentation.virtual_time,
            present_at: presentation.present_at,
            skipped: presentation.skipped,
        };
        write_row(
            &mut self.writer,
            "take",
            now,
            self.selected,
            picture.map(|picture| picture.serial),
            changed_pixels(self.presented.as_ref(), picture),
            speed_percent,
        )
    }

    pub fn present(
        &mut self,
        picture: Option<&Picture>,
        now: Duration,
        speed_percent: Option<u64>,
    ) -> io::Result<()> {
        write_row(
            &mut self.writer,
            "present",
            now,
            self.selected,
            picture.map(|picture| picture.serial),
            changed_pixels(self.presented.as_ref(), picture),
            speed_percent,
        )?;
        // A take can be superseded before a paint; only a successful present
        // changes the comparison baseline. Cloning shares immutable pixels.
        self.presented = picture.cloned();
        Ok(())
    }

    pub fn next_flush(&self) -> Duration {
        self.next_flush
    }

    pub fn flush_due(&mut self, now: Duration) -> io::Result<()> {
        if now >= self.next_flush {
            self.flush()?;
            self.next_flush = now.saturating_add(Duration::from_secs(1));
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn write_header(writer: &mut impl Write, clock: Rate, period: Duration) -> io::Result<()> {
    writeln!(
        writer,
        "# virtual_ticks_per_second={}/{},monitor_refresh_period_ns={}",
        clock.numerator,
        clock.denominator,
        period.as_nanos()
    )?;
    writeln!(
        writer,
        "kind,host_ns,virtual_ticks,present_at_ns,skipped,serial,changed_pixels,speed_percent"
    )
}

fn write_row(
    writer: &mut impl Write,
    kind: &str,
    now: Duration,
    metadata: Metadata,
    serial: Option<u64>,
    changed_pixels: u64,
    speed_percent: Option<u64>,
) -> io::Result<()> {
    write!(writer, "{kind},{},", now.as_nanos())?;
    if let Some(ticks) = metadata.virtual_time {
        write!(writer, "{}", ticks.0)?;
    }
    write!(writer, ",")?;
    if let Some(at) = metadata.present_at {
        write!(writer, "{}", at.as_nanos())?;
    }
    write!(writer, ",{},", metadata.skipped)?;
    if let Some(serial) = serial {
        write!(writer, "{serial}")?;
    }
    write!(writer, ",{changed_pixels},")?;
    if let Some(speed) = speed_percent {
        write!(writer, "{speed}")?;
    }
    writeln!(writer)
}

/// Compare raster coordinates, counting added/removed coordinates as changes.
/// Serials can be reused after a load, so they cannot stand in for pixel equality.
fn changed_pixels(previous: Option<&Picture>, picture: Option<&Picture>) -> u64 {
    let (Some(previous), Some(picture)) = (previous, picture) else {
        return previous
            .or(picture)
            .map_or(0, |picture| picture.pixels.len() as u64);
    };
    let width = previous.width.min(picture.width) as usize;
    let height = previous.height.min(picture.height) as usize;
    let mut equal = 0;
    for y in 0..height {
        let old = &previous.pixels[y * previous.width as usize..][..width];
        let new = &picture.pixels[y * picture.width as usize..][..width];
        equal += old.iter().zip(new).filter(|(old, new)| old == new).count() as u64;
    }
    previous.pixels.len() as u64 + picture.pixels.len() as u64 - (width * height) as u64 - equal
}

#[cfg(test)]
mod tests;
