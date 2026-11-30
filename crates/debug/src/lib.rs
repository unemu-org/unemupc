// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host-free, read-only PC guest debugger: one command line in, one reply out.
//!
//! Intel 80386 Programmer's Reference Manual §§2, 5, 6, 7 and 15 describe the
//! register, segmentation, paging, interrupt, task and V86 views. See
//! `backlog/docs/design/debugger.md` §§4–9. Inspection has no guest effects.
//! Only `step` executes the machine, through its normal exact-cap scheduler,
//! preserving IRQs, device clocks, REP iteration accounting and halted time.
//! Stepping requires an interpreter-configured CPU: the pinned backend has
//! no production engine switch. Views work with either engine. No debug code
//! is called by ordinary machine execution.

#![forbid(unsafe_code)]

pub mod memory;
mod views;

use cpu::Cpu;
use machine::{Machine, RunOutcome};
use memory::{Address, DebugError, GuestMemory};

/// The publication class is decided before execution or reading any memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputClass {
    Structural,
    GuestContent,
}

/// A complete reply; errors never carry a partial memory dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub class: OutputClass,
    pub success: bool,
    pub text: String,
    pub position: Position,
}

/// The same coordinate as the machine runner's exact step cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    /// Includes REP iterations and instruction-equivalent halted time.
    pub steps: u64,
    /// Whole CPU instructions only.
    pub retired: u64,
}

impl Position {
    pub fn of<C: Cpu>(machine: &Machine<C>) -> Self {
        Self {
            steps: machine.virtual_time(),
            retired: machine.cpu().retired(),
        }
    }
}

impl std::fmt::Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "step={} retired={}", self.steps, self.retired)
    }
}

/// Per-client output permission. Structural output is the default; a front end
/// must explicitly enable guest content, including register and task values.
#[derive(Default)]
pub struct Debugger {
    guest_content: bool,
}

impl Debugger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_guest_content(&mut self, enabled: bool) {
        self.guest_content = enabled;
    }

    /// Execute exactly one command; this method never accesses the host.
    pub fn execute<C: Cpu>(&self, machine: &mut Machine<C>, line: &str) -> Reply {
        let command = parse(line);
        let class = command
            .as_ref()
            .map_or(OutputClass::Structural, Command::class);
        let result = command.and_then(|command| {
            if class == OutputClass::GuestContent && !self.guest_content {
                return Err(DebugError::ContentDisabled);
            }
            match command {
                Command::Help => Ok(HELP.to_string()),
                Command::Pos => Ok(format!("{}\n", Position::of(machine))),
                Command::Step(count) => step(machine, count, self.guest_content),
                Command::Dev => Ok(format!(
                    "halted={} device_tick={}\ndevice register views deferred\n",
                    machine.halted(),
                    machine.clock().0
                )),
                command => {
                    let registers = machine
                        .cpu()
                        .debug_registers()
                        .ok_or(DebugError::Unsupported("CPU debug registers unavailable"))?;
                    let read = |address| machine.cpu().debug_read_physical(address);
                    let memory = GuestMemory {
                        registers: &registers,
                        read_physical: &read,
                    };
                    views::execute(command, &registers, &memory)
                }
            }
        });
        let position = Position::of(machine);
        match result {
            Ok(text) => Reply {
                class,
                success: true,
                text,
                position,
            },
            Err(error) => Reply {
                class,
                success: false,
                text: format!("error: {error}\n"),
                position,
            },
        }
    }
}

fn step<C: Cpu>(
    machine: &mut Machine<C>,
    count: u64,
    guest_content: bool,
) -> Result<String, DebugError> {
    if !machine.cpu().debug_can_step() {
        return Err(DebugError::Unsupported(
            "step requires an interpreter-configured machine; recreate with cpu.engine=interpreter",
        ));
    }
    let mut stop = RunOutcome::RetiredCapReached;
    for _ in 0..count {
        let cap = machine
            .virtual_time()
            .checked_add(1)
            .ok_or(DebugError::Overflow)?;
        stop = machine.run_bounded(Some(cap)).map_err(|error| {
            execution_error(
                &error,
                machine.cpu().debug_registers().as_ref(),
                guest_content,
            )
        })?;
        if stop != RunOutcome::RetiredCapReached {
            break;
        }
    }
    Ok(format!("{} stop={stop:?}\n", Position::of(machine)))
}

#[derive(Clone, Debug)]
pub(crate) enum Command {
    Help,
    Pos,
    Regs,
    Gdt,
    Idt,
    Ldt,
    Tss,
    Dev,
    Pt(u32),
    Xlat(Address),
    Dump(Address, usize),
    Disassemble(Option<Address>, usize),
    Step(u64),
}

impl Command {
    fn class(&self) -> OutputClass {
        match self {
            Self::Regs | Self::Tss | Self::Dump(..) | Self::Disassemble(..) => {
                OutputClass::GuestContent
            }
            _ => OutputClass::Structural,
        }
    }
}

fn parse(line: &str) -> Result<Command, DebugError> {
    let words: Vec<_> = line.split_whitespace().collect();
    let error = DebugError::Command("see help for syntax");
    let (name, args) = words.split_first().ok_or(error.clone())?;
    Ok(match (*name, args) {
        ("help", []) => Command::Help,
        ("pos", []) => Command::Pos,
        ("regs", []) => Command::Regs,
        ("gdt", []) => Command::Gdt,
        ("idt", []) => Command::Idt,
        ("ldt", []) => Command::Ldt,
        ("tss", []) => Command::Tss,
        ("dev", []) => Command::Dev,
        ("pt", [at]) => Command::Pt(hex(at)?),
        ("xlat", [at]) => Command::Xlat(address(at)?),
        ("xp" | "x", [at] | [at, _]) => {
            let at = if *name == "xp" {
                Address::Physical(hex(at)?)
            } else {
                Address::Linear(hex(at)?)
            };
            Command::Dump(at, count(args.get(1), 64, 4096)?)
        }
        ("u", [] | [_] | [_, _]) => Command::Disassemble(
            args.first().map(|at| address(at)).transpose()?,
            count(args.get(1), 8, 256)?,
        ),
        ("step", [] | [_]) => Command::Step(count(args.first(), 1, 1_000_000)? as u64),
        _ => return Err(error),
    })
}

fn count(value: Option<&&str>, default: usize, maximum: usize) -> Result<usize, DebugError> {
    let Some(value) = value else {
        return Ok(default);
    };
    value
        .parse::<usize>()
        .ok()
        .filter(|count| *count > 0 && *count <= maximum)
        .ok_or(DebugError::Command(
            "count must be a positive decimal within the command limit",
        ))
}

fn hex(value: &str) -> Result<u32, DebugError> {
    u32::from_str_radix(
        value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .unwrap_or(value),
        16,
    )
    .map_err(|_| DebugError::Command("address must be a 32-bit hexadecimal number"))
}

fn address(value: &str) -> Result<Address, DebugError> {
    let Some((segment, offset)) = value.split_once(':') else {
        return Ok(Address::Linear(hex(value)?));
    };
    let offset = hex(offset)?;
    if segment == "p" {
        return Ok(Address::Physical(offset));
    }
    if let Some(index) = ["cs", "ds", "es", "ss", "fs", "gs"]
        .iter()
        .position(|name| *name == segment)
    {
        return Ok(Address::Cached(index, offset));
    }
    let selector = u16::try_from(hex(segment)?)
        .map_err(|_| DebugError::Command("selector exceeds 16 bits"))?;
    Ok(Address::Selector(selector, offset))
}

const HELP: &str = "pos                    step and retired counts
regs                   full CPU view [guest content]
gdt | idt | ldt         descriptor tables
tss                    task state [guest content]
pt <linear>            page-table walk
xlat <address>         selector/linear to physical
xp <physical> [len]    physical hex dump [guest content]
x <linear> [len]       linear hex dump [guest content]
u [address] [n]        Intel disassembly [guest content]
dev                    clock and halt summary
step [n]               interpreter steps (REP iterations count separately)
help                   this command list
addresses: hex; p:hex physical, cs:hex cached, 0028:hex descriptor
counts: decimal; dump <=4096 bytes, u <=256 instructions, step <=1000000
";

fn execution_error(
    error: &machine::MachineError,
    registers: Option<&cpu::DebugRegisters>,
    guest_content: bool,
) -> DebugError {
    use cpu::CpuError;
    use machine::MachineError;
    if guest_content {
        return DebugError::Execution(error.to_string());
    }
    let (kind, location) = match error {
        MachineError::Cpu(error) => match error {
            CpuError::UnsupportedInstruction { cs, addr, .. } => {
                ("unsupported-instruction", Some((*cs, *addr)))
            }
            CpuError::Fault { cs, ip, .. } => ("cpu-fault", Some((*cs, *ip))),
            CpuError::UnsupportedSystem { cs, ip, .. } => ("unsupported-system", Some((*cs, *ip))),
            CpuError::DeliveryStalled { cs, ip, .. } => ("delivery-stalled", Some((*cs, *ip))),
            CpuError::ResetStorm { cs, ip, .. } => ("reset-storm", Some((*cs, *ip))),
            CpuError::Memory(_) => ("guest-memory", None),
            CpuError::Unmapped { .. } => ("unmapped-access", None),
            CpuError::UnexpectedExit { .. } => ("unexpected-exit", None),
        },
        MachineError::Bus(_) => ("bus", None),
        MachineError::Exception { .. } => ("guest-exception", None),
    };
    let location =
        location.or_else(|| registers.map(|r| (r.segments[0].selector, u64::from(r.eip))));
    let text = match location {
        Some((cs, ip)) => {
            let linear = registers
                .filter(|r| r.segments[0].selector == cs)
                .map(|r| r.segments[0].base.wrapping_add(ip as u32));
            format!(
                "{kind} at {cs:04x}:{ip:08x} linear={}",
                linear.map_or_else(|| "unavailable".to_string(), |at| format!("{at:08x}"))
            )
        }
        None => format!("{kind} at unavailable linear=unavailable"),
    };
    DebugError::Execution(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpu::{x86jit_backend::RealSegments, CpuError, X86JitCpu};

    #[test]
    fn unsupported_instruction_text_obeys_guest_content_gate() {
        let mut cpu =
            X86JitCpu::new_real16_bare(0x20000, 0x700, 0x72b, RealSegments::flat(0)).unwrap();
        cpu.map_ram(0, 0x10000).unwrap();
        cpu.write_mem(0x772b, &[0x0f, 0x20, 0xc0]).unwrap();
        let error = cpu.run(None).unwrap_err();
        assert!(
            matches!(&error, CpuError::UnsupportedInstruction { bytes, .. } if bytes == &[0x0f, 0x20, 0xc0])
        );
        let mut state = X86JitCpu::new_i386_bare(0x700, 0x72b, RealSegments::flat(0))
            .unwrap()
            .debug_registers()
            .unwrap();
        state.segments[0].base = 0x7000;
        let error = machine::MachineError::Cpu(error);
        assert_eq!(
            execution_error(&error, Some(&state), false).to_string(),
            "execution: unsupported-instruction at 0700:0000072b linear=0000772b"
        );
        assert!(execution_error(&error, Some(&state), true)
            .to_string()
            .contains("bytes 0f 20 c0"));
    }
}
