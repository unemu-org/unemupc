// SPDX-License-Identifier: AGPL-3.0-or-later
//! Text views of Intel 80386 registers, descriptors, gates and tasks (PRM §§2,
//! 5, 6 and 7), plus iced-x86 Intel disassembly. See debugger.md §§4 and 9.

use cpu::{stop_report::SegmentView, DebugMode, DebugRegisters};
use iced_x86::{Decoder, DecoderOptions, Formatter, IntelFormatter};

use crate::{
    memory::{decode_descriptor, Address, DebugError, GuestMemory},
    Command,
};

pub(crate) fn execute(
    command: Command,
    registers: &DebugRegisters,
    memory: &GuestMemory<'_>,
) -> Result<String, DebugError> {
    match command {
        Command::Regs => Ok(regs(registers)),
        Command::Gdt => table(
            "gdt",
            registers.gdtr.base,
            u32::from(registers.gdtr.limit),
            memory,
            false,
        ),
        Command::Idt => table(
            "idt",
            registers.idtr.base,
            u32::from(registers.idtr.limit),
            memory,
            true,
        ),
        Command::Ldt => {
            let ldt = registers.ldtr;
            if ldt.unusable || ldt.selector & !3 == 0 || ldt.attributes & 0x9f != 0x82 {
                return Ok("ldt unavailable\n".to_string());
            }
            table("ldt", ldt.base, ldt.limit, memory, false)
        }
        Command::Tss => tss(registers.tr, memory),
        Command::Pt(linear) => {
            let walk = memory.walk(linear)?;
            let mut text = format!("linear={linear:08x} paging={}\n", registers.paging);
            if let Some((address, value)) = walk.pde {
                text.push_str(&format!("pde physical={address:08x} value={value:08x}\n"));
            }
            if let Some((address, value)) = walk.pte {
                text.push_str(&format!("pte physical={address:08x} value={value:08x}\n"));
            }
            text.push_str(&format!(
                "physical={:08x} page_bytes={} rw={} user={}\n",
                walk.physical, walk.page_bytes, walk.writable, walk.user
            ));
            Ok(text)
        }
        Command::Xlat(address) => {
            let physical = memory.translate(address)?;
            Ok(match address {
                Address::Physical(_) => format!("physical={physical:08x}\n"),
                Address::Linear(at) => format!("linear={at:08x} physical={physical:08x}\n"),
                _ => format!(
                    "{}linear={:08x} physical={physical:08x}\n",
                    location(address, registers),
                    memory.linear(address)?
                ),
            })
        }
        Command::Dump(address, count) => dump(address, count, memory),
        Command::Disassemble(address, count) => disassemble(
            address.unwrap_or(Address::Cached(0, registers.eip)),
            count,
            memory,
        ),
        _ => Err(DebugError::Command("view unavailable")),
    }
}

fn segment(name: &str, segment: SegmentView) -> String {
    format!(
        "{name}={:04x} base={:08x} limit={:08x} attr={:04x} unusable={}\n",
        segment.selector, segment.base, segment.limit, segment.attributes, segment.unusable
    )
}

fn regs(registers: &DebugRegisters) -> String {
    let mut text = format!(
        "mode={} bits={} cpl={} paging={} a20={}\n",
        registers.mode.name(),
        if registers.mode == DebugMode::Real && registers.segments[0].attributes & 0x4000 != 0 {
            32
        } else {
            registers.mode.bitness()
        },
        registers.cpl,
        registers.paging,
        registers.a20
    );
    for (index, (name, value)) in ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"]
        .into_iter()
        .zip(registers.gpr)
        .enumerate()
    {
        text.push_str(&format!(
            "{name}={value:08x}{}",
            if index % 4 == 3 { "\n" } else { " " }
        ));
    }
    text.push_str(&format!(
        "eip={:08x} eflags={:08x}\n",
        registers.eip, registers.eflags
    ));
    for (name, cache) in ["cs", "ds", "es", "ss", "fs", "gs"]
        .into_iter()
        .zip(registers.segments)
    {
        text.push_str(&segment(name, cache));
    }
    text.push_str(&format!(
        "cr0={:08x} cr2={:08x} cr3={:08x} cr4={}\n",
        registers.cr0,
        registers.cr2,
        registers.cr3,
        registers
            .cr4
            .map_or_else(|| "unavailable".to_string(), |cr4| format!("{cr4:08x}"))
    ));
    text.push_str(&format!(
        "gdtr base={:08x} limit={:04x}\n",
        registers.gdtr.base, registers.gdtr.limit
    ));
    text.push_str(&format!(
        "idtr base={:08x} limit={:04x}\n",
        registers.idtr.base, registers.idtr.limit
    ));
    text.push_str(&segment("ldtr", registers.ldtr));
    text.push_str(&segment("tr", registers.tr));
    text
}

fn table(
    name: &str,
    base: u32,
    limit: u32,
    memory: &GuestMemory<'_>,
    idt: bool,
) -> Result<String, DebugError> {
    // V86 interrupts use protected-mode IDT gates, unlike real-mode IVT entries.
    let real = idt && memory.registers.mode == DebugMode::Real;
    let stride = if real { 4 } else { 8 };
    let count = (u64::from(limit) + 1) / stride;
    if count > 8192 {
        return Err(DebugError::Unsupported(
            "descriptor table exceeds 8192 entries",
        ));
    }
    let mut text = format!("{name} base={base:08x} limit={limit:08x} entries={count}\n");
    for index in 0..count {
        let at = base
            .checked_add((index * stride) as u32)
            .ok_or(DebugError::Overflow)?;
        let bytes = memory.linear_bytes(at, stride as usize)?;
        if real {
            text.push_str(&format!(
                "{index:02x} target={:04x}:{:04x}\n",
                word(&bytes, 2),
                word(&bytes, 0)
            ));
        } else if idt {
            let kind = bytes[5] & 15;
            let offset = u32::from(word(&bytes, 0))
                | if kind == 14 || kind == 15 {
                    u32::from(word(&bytes, 6)) << 16
                } else {
                    0
                };
            text.push_str(&format!(
                "{index:02x} selector={:04x} offset={offset:08x} type={kind:x} dpl={} present={}\n",
                word(&bytes, 2),
                (bytes[5] >> 5) & 3,
                bytes[5] & 0x80 != 0
            ));
        } else {
            let selector = (index * 8) as u16 | if name == "ldt" { 4 } else { 0 };
            let access = bytes[5];
            let kind = access & 15;
            let descriptor = decode_descriptor(selector, &bytes, memory.registers.descriptor_386);
            if access & 0x10 != 0 {
                text.push_str(&segment("selector", descriptor));
            } else if let Some(name) = match kind {
                4 => Some("call16"),
                5 => Some("task"),
                6 => Some("interrupt16"),
                7 => Some("trap16"),
                12 => Some("call32"),
                14 => Some("interrupt32"),
                15 => Some("trap32"),
                _ => None,
            } {
                let offset = if kind == 5 {
                    0
                } else {
                    u32::from(word(&bytes, 0))
                        | if memory.registers.descriptor_386 && matches!(kind, 12 | 14 | 15) {
                            u32::from(word(&bytes, 6)) << 16
                        } else {
                            0
                        }
                };
                let parameters = if matches!(kind, 4 | 12) {
                    bytes[4] & 31
                } else {
                    0
                };
                text.push_str(&format!("selector={selector:04x} type={name} target={:04x}:{offset:08x} parameters={parameters} dpl={} present={}\n",
                    word(&bytes, 2), (access >> 5) & 3, access & 0x80 != 0));
            } else {
                let name = match kind {
                    1 => "tss16-available",
                    2 => "ldt",
                    3 => "tss16-busy",
                    9 => "tss32-available",
                    11 => "tss32-busy",
                    _ => "reserved",
                };
                text.push_str(&format!("selector={selector:04x} type={name} base={:08x} limit={:08x} dpl={} present={}\n",
                    descriptor.base, descriptor.limit, (access >> 5) & 3, access & 0x80 != 0));
            }
        }
    }
    Ok(text)
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn tss(tr: SegmentView, memory: &GuestMemory<'_>) -> Result<String, DebugError> {
    if tr.unusable || tr.selector & !7 == 0 {
        return Ok("tss unavailable\n".to_string());
    }
    let kind = tr.attributes & 0x1f;
    if tr.attributes & 0x80 == 0 || ![1, 3, 9, 11].contains(&kind) {
        return Err(DebugError::Unsupported("TR does not cache a present TSS"));
    }
    let wide = kind == 9 || kind == 11;
    let size = if wide { 104 } else { 44 };
    if tr.limit < size - 1 {
        return Err(DebugError::Segment {
            selector: tr.selector,
            reason: "TSS below minimum limit",
        });
    }
    let bytes = memory.linear_bytes(tr.base, size as usize)?;
    let mut text = segment("tr", tr);
    text.push_str(&format!(
        "tss bits={} backlink={:04x}\n",
        if wide { 32 } else { 16 },
        word(&bytes, 0)
    ));
    if wide {
        for (name, offset) in [
            ("esp0", 4),
            ("esp1", 12),
            ("esp2", 20),
            ("cr3", 28),
            ("eip", 32),
            ("eflags", 36),
            ("eax", 40),
            ("ecx", 44),
            ("edx", 48),
            ("ebx", 52),
            ("esp", 56),
            ("ebp", 60),
            ("esi", 64),
            ("edi", 68),
        ] {
            let value =
                u32::from(word(&bytes, offset)) | (u32::from(word(&bytes, offset + 2)) << 16);
            text.push_str(&format!("{name}={value:08x}\n"));
        }
        for (name, offset) in [
            ("ss0", 8),
            ("ss1", 16),
            ("ss2", 24),
            ("es", 72),
            ("cs", 76),
            ("ss", 80),
            ("ds", 84),
            ("fs", 88),
            ("gs", 92),
            ("ldt", 96),
            ("trap", 100),
            ("iomap", 102),
        ] {
            text.push_str(&format!("{name}={:04x}\n", word(&bytes, offset)));
        }
    } else {
        for (name, offset) in [
            ("sp0", 2),
            ("ss0", 4),
            ("sp1", 6),
            ("ss1", 8),
            ("sp2", 10),
            ("ss2", 12),
            ("ip", 14),
            ("flags", 16),
            ("ax", 18),
            ("cx", 20),
            ("dx", 22),
            ("bx", 24),
            ("sp", 26),
            ("bp", 28),
            ("si", 30),
            ("di", 32),
            ("es", 34),
            ("cs", 36),
            ("ss", 38),
            ("ds", 40),
            ("ldt", 42),
        ] {
            text.push_str(&format!("{name}={:04x}\n", word(&bytes, offset)));
        }
    }
    Ok(text)
}

fn dump(address: Address, count: usize, memory: &GuestMemory<'_>) -> Result<String, DebugError> {
    let mut text = String::new();
    for index in 0..count {
        let current = address.advance(index as u32)?;
        if index % 16 == 0 {
            if index > 0 {
                text.push('\n');
            }
            text.push_str(&format!(
                "{}physical={:08x}:",
                location(current, memory.registers),
                memory.translate(current)?
            ));
        }
        text.push_str(&format!(" {:02x}", memory.byte(current)?));
    }
    text.push('\n');
    Ok(text)
}

fn location(address: Address, registers: &DebugRegisters) -> String {
    match address {
        Address::Selector(selector, offset) => format!("{selector:04x}:{offset:08x} "),
        Address::Cached(index, offset) => {
            format!("{:04x}:{offset:08x} ", registers.segments[index].selector)
        }
        Address::Linear(at) => format!("linear={at:08x} "),
        Address::Physical(_) => String::new(),
    }
}

fn disassemble(
    mut address: Address,
    count: usize,
    memory: &GuestMemory<'_>,
) -> Result<String, DebugError> {
    let bitness = memory.bitness(address)?;
    let mut formatter = IntelFormatter::new();
    formatter.options_mut().set_uppercase_hex(false);
    let mut text = String::new();
    for index in 0..count {
        let mut bytes = Vec::with_capacity(15);
        let mut fetch_error = None;
        for index in 0..15 {
            match address.advance(index).and_then(|at| memory.byte(at)) {
                Ok(byte) => bytes.push(byte),
                Err(error) => {
                    fetch_error = Some(error);
                    break;
                }
            }
        }
        if bytes.is_empty() {
            return Err(fetch_error.unwrap_or(DebugError::Overflow));
        }
        let ip = match address {
            Address::Selector(_, at) | Address::Cached(_, at) => at,
            Address::Physical(at) | Address::Linear(at) => at,
        };
        let instruction =
            Decoder::with_ip(bitness, &bytes, u64::from(ip), DecoderOptions::NONE).decode();
        if instruction.is_invalid() {
            if let Some(error) = fetch_error {
                return Err(error);
            }
        }
        let mut assembly = String::new();
        formatter.format(&instruction, &mut assembly);
        let encoded: String = bytes[..instruction.len()]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let linear = if matches!(address, Address::Physical(_)) {
            "linear=unavailable".to_string()
        } else {
            format!("linear={:08x}", memory.linear(address)?)
        };
        let prefix = if matches!(address, Address::Linear(_)) {
            String::new()
        } else {
            location(address, memory.registers)
        };
        text.push_str(&format!(
            "{prefix}{linear} physical={:08x} bytes={encoded} {assembly}\n",
            memory.translate(address)?
        ));
        if index + 1 < count {
            let mask = if bitness == 16 { 0xffff } else { u32::MAX };
            let next = |offset: u32| offset.wrapping_add(instruction.len() as u32) & mask;
            address = match address {
                Address::Selector(selector, offset) => Address::Selector(selector, next(offset)),
                Address::Cached(segment, offset) => Address::Cached(segment, next(offset)),
                _ => address.advance(instruction.len() as u32)?,
            };
        }
    }
    Ok(text)
}

#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;
