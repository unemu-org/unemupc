// SPDX-License-Identifier: AGPL-3.0-or-later
//! Project-made ISO 9660 / El Torito fixture. ISO 9660 §§8.4, 9.1; El Torito
//! Bootable CD-ROM Format Specification §§2.1, 2.2, 2.3 and 2.4.

pub const CONTENT: &[u8] = b"UNEMU CD-ROM FILE READ OK\r\n";
fn both16(bytes: &mut [u8], value: u16) {
    bytes[..2].copy_from_slice(&value.to_le_bytes());
    bytes[2..4].copy_from_slice(&value.to_be_bytes());
}
fn both32(bytes: &mut [u8], value: u32) {
    bytes[..4].copy_from_slice(&value.to_le_bytes());
    bytes[4..8].copy_from_slice(&value.to_be_bytes());
}
fn record(lba: u32, length: u32, name: &[u8], directory: bool) -> Vec<u8> {
    let mut bytes = vec![0; (33 + name.len()).next_multiple_of(2)];
    bytes[0] = bytes.len() as u8;
    both32(&mut bytes[2..10], lba);
    both32(&mut bytes[10..18], length);
    bytes[18..25].copy_from_slice(&[80, 1, 1, 0, 0, 0, 0]);
    bytes[25] = if directory { 2 } else { 0 };
    both16(&mut bytes[28..32], 1);
    bytes[32] = name.len() as u8;
    bytes[33..33 + name.len()].copy_from_slice(name);
    bytes
}

/// One cooked data track with a root README.TXT and a no-emulation boot image.
/// The boot program uses no filesystem or host compiler: its entire machine
/// code is emitted below and contains only our own diagnostic marker.
pub fn image() -> Vec<u8> {
    image_with(b"UNEMUCD", CONTENT)
}

/// [`image`] with another volume identifier (up to 32 d-characters) and
/// README.TXT contents (up to one sector), so two discs differ in both.
pub fn image_with(volume: &[u8], content: &[u8]) -> Vec<u8> {
    assert!(volume.len() <= 32 && content.len() <= 2048);
    let mut image = vec![0; 32 * 2048];
    let pvd = &mut image[16 * 2048..17 * 2048];
    pvd[..7].copy_from_slice(b"\x01CD001\x01");
    pvd[8..40].fill(b' ');
    pvd[8..13].copy_from_slice(b"UNEMU");
    pvd[40..72].fill(b' ');
    pvd[40..40 + volume.len()].copy_from_slice(volume);
    both32(&mut pvd[80..88], 32);
    both16(&mut pvd[120..124], 1);
    both16(&mut pvd[124..128], 1);
    both16(&mut pvd[128..132], 2048);
    both32(&mut pvd[132..140], 10);
    pvd[140..144].copy_from_slice(&19u32.to_le_bytes());
    pvd[148..152].copy_from_slice(&20u32.to_be_bytes());
    pvd[156..190].copy_from_slice(&record(21, 2048, &[0], true));
    pvd[881] = 1;
    for i in [813, 830, 847, 864] {
        pvd[i..i + 16].copy_from_slice(b"1980010100000000");
    }
    let boot = &mut image[17 * 2048..18 * 2048];
    boot[..7].copy_from_slice(b"\x00CD001\x01");
    boot[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    boot[71..75].copy_from_slice(&22u32.to_le_bytes());
    image[18 * 2048..18 * 2048 + 7].copy_from_slice(b"\xFFCD001\x01");
    for (lba, big) in [(19, false), (20, true)] {
        let path = &mut image[lba * 2048..lba * 2048 + 10];
        path[0] = 1;
        path[2..6].copy_from_slice(&if big {
            21u32.to_be_bytes()
        } else {
            21u32.to_le_bytes()
        });
        path[6..8].copy_from_slice(&if big {
            1u16.to_be_bytes()
        } else {
            1u16.to_le_bytes()
        });
    }
    let root = [
        record(21, 2048, &[0], true),
        record(21, 2048, &[1], true),
        record(24, content.len() as u32, b"README.TXT;1", false),
    ]
    .concat();
    image[21 * 2048..21 * 2048 + root.len()].copy_from_slice(&root);
    let cat = &mut image[22 * 2048..23 * 2048];
    cat[0] = 1;
    cat[4..9].copy_from_slice(b"UNEMU");
    cat[30] = 0x55;
    cat[31] = 0xAA;
    let checksum = cat[..32].as_chunks::<2>().0.iter().fold(0u16, |sum, word| {
        sum.wrapping_add(u16::from_le_bytes([word[0], word[1]]))
    });
    cat[28..30].copy_from_slice(&0u16.wrapping_sub(checksum).to_le_bytes());
    cat[32] = 0x88;
    cat[38..40].copy_from_slice(&4u16.to_le_bytes());
    cat[40..44].copy_from_slice(&23u32.to_le_bytes());
    let mut program = vec![0xFA, 0xBA, 0x02, 0x04];
    for byte in b"UNEMU EL TORITO BOOT OK\n" {
        program.extend_from_slice(&[0xB0, *byte, 0xEE]);
    }
    program.extend_from_slice(&[0xF4, 0xEB, 0xFD]);
    image[23 * 2048..23 * 2048 + program.len()].copy_from_slice(&program);
    image[24 * 2048..24 * 2048 + content.len()].copy_from_slice(content);
    image
}
