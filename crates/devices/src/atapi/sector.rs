// SPDX-License-Identifier: AGPL-3.0-or-later
//! CD-ROM integrity codes, ECMA-130 §14.3–14.6 and Annex A (RSPC).
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.

/// CD-ROM EDC (reflected polynomial 0xD8018001, zero initial remainder).
/// ECMA-130 §14.3 covers sync, header and payload for Mode 1.
pub fn edc(bytes: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xD8018001 & 0u32.wrapping_sub(crc & 1));
        }
    }
    crc
}

/// Expected Mode 1 P/Q parity, ECMA-130 Annex A. Q includes the expected P
/// bytes, so damaged P bytes cannot hide a valid Q field.
pub fn mode1_ecc(raw: &[u8; 2352]) -> [u8; 276] {
    let mut forward = [0; 256];
    let mut backward = [0; 256];
    for i in 0..256 {
        let doubled = ((i << 1) ^ if i & 0x80 != 0 { 0x11D } else { 0 }) as u8;
        forward[i] = doubled;
        backward[usize::from(doubled) ^ i] = i as u8;
    }
    let mut data = *raw;
    let mut result = [0; 276];
    for (major, minor, stride, step, offset) in [(86, 24, 2, 86, 0), (52, 43, 86, 88, 172)] {
        let size = major * minor;
        for m in 0..major {
            let mut index = (m >> 1) * stride + (m & 1);
            let (mut a, mut b) = (0u8, 0u8);
            for _ in 0..minor {
                let value = data[12 + index];
                index = (index + step) % size;
                a = forward[usize::from(a ^ value)];
                b ^= value;
            }
            a = backward[usize::from(forward[usize::from(a)] ^ b)];
            result[offset + m] = a;
            result[offset + m + major] = a ^ b;
        }
        if offset == 0 {
            data[2076..2248].copy_from_slice(&result[..172]);
        }
    }
    result
}

/// Integrity only; no attempt to repair a damaged image. ECMA-130 §14.
pub fn mode1_valid(raw: &[u8; 2352]) -> bool {
    raw[2064..2068] == edc(&raw[..2064]).to_le_bytes() && raw[2076..] == mode1_ecc(raw)
}

/// XA Form 1 EDC covers both subheaders and data (MMC-2 §4.2.2.7,
/// Table 13). Its ECMA-130 Annex A RSPC uses a zeroed address/mode header
/// so relocation leaves the integrity fields unchanged.
pub fn mode2_form1_valid(raw: &[u8; 2352]) -> bool {
    let mut parity_input = *raw;
    parity_input[12..16].fill(0);
    raw[2072..2076] == edc(&raw[16..2072]).to_le_bytes() && raw[2076..] == mode1_ecc(&parity_input)
}

/// XA Form 2 has optional EDC over subheaders and data, no RSPC
/// (MMC-2 §4.2.2.7, Table 15). All-zero EDC means it was omitted.
pub fn mode2_form2_valid(raw: &[u8; 2352]) -> bool {
    raw[2348..] == [0; 4] || raw[2348..] == edc(&raw[16..2348]).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdrom_edc_known_vectors_and_flipped_payload() {
        assert_eq!(edc(b""), 0);
        assert_eq!(edc(b"123456789"), 0x6EC2EDC4);
        let mut raw = [0; 2352];
        raw[1..11].fill(255);
        raw[12..16].copy_from_slice(&[0, 2, 0, 1]);
        // Independent bitwise polynomial division of a zero-filled Mode 1 frame.
        assert_eq!(edc(&raw[..2064]), 0x2B6813C5);
        raw[2064..2068].copy_from_slice(&0x2B6813C5u32.to_le_bytes());
        let parity = mode1_ecc(&raw);
        raw[2076..].copy_from_slice(&parity);
        assert!(mode1_valid(&raw));
        raw[100] ^= 1;
        assert!(!mode1_valid(&raw));
        raw[100] ^= 1;
        raw[2248] ^= 1;
        assert_eq!(edc(&raw[..2064]), 0x2B6813C5);
        assert!(!mode1_valid(&raw));
    }
}
