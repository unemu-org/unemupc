// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use std::sync::Arc;
use unemu_core_api::FrameArea;

fn picture(width: u32, pixels: &[u32]) -> Picture {
    let height = pixels.len() as u32 / width;
    Picture {
        width,
        height,
        pixels: Arc::from(pixels),
        aspect: (1, 1),
        serial: 7,
        visible: FrameArea::new(0, 0, width, height),
    }
}

#[test]
fn csv_preserves_exact_rate_nanoseconds_and_optional_fields() {
    let mut bytes = Vec::new();
    write_header(
        &mut bytes,
        Rate::new(315_000_000, 22),
        Duration::from_nanos(16_666_666),
    )
    .unwrap();
    write_row(
        &mut bytes,
        "take",
        Duration::from_nanos(123),
        Metadata {
            virtual_time: Some(Ticks(u64::MAX)),
            present_at: Some(Duration::from_nanos(101)),
            skipped: 3,
        },
        Some(7),
        12,
        Some(99),
    )
    .unwrap();
    write_row(
        &mut bytes,
        "present",
        Duration::from_nanos(150),
        Metadata::default(),
        None,
        12,
        None,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        concat!(
        "# virtual_ticks_per_second=157500000/11,monitor_refresh_period_ns=16666666\n",
        "kind,host_ns,virtual_ticks,present_at_ns,skipped,serial,changed_pixels,speed_percent\n",
        "take,123,18446744073709551615,101,3,7,12,99\n",
        "present,150,,,0,,12,\n"
    )
    );
}

#[test]
fn pixel_count_uses_values_even_when_serials_match_or_differ() {
    let old = picture(2, &[1, 2, 3, 4]);
    let mut same = old.clone();
    same.serial += 1;
    assert_eq!(changed_pixels(Some(&old), Some(&same)), 0);
    let new = picture(2, &[1, 9, 3, 8]);
    assert_eq!(old.serial, new.serial);
    assert_eq!(changed_pixels(Some(&old), Some(&new)), 2);
    assert_eq!(changed_pixels(None, Some(&old)), 4);
    assert_eq!(changed_pixels(Some(&old), None), 4);
    assert_eq!(changed_pixels(None, None), 0);
}

#[test]
fn pixel_count_compares_coordinates_across_raster_resizes() {
    let old = picture(2, &[1, 2, 3, 4]);
    let wide = picture(4, &[1, 2, 3, 4]);
    assert_eq!(changed_pixels(Some(&old), Some(&wide)), 4);
    let larger = picture(3, &[1, 2, 0, 3, 9, 0]);
    assert_eq!(changed_pixels(Some(&old), Some(&larger)), 3);
    assert_eq!(changed_pixels(Some(&larger), Some(&old)), 3);
}
