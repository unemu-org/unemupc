// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only, single-client GDB remote adapter for an interpreter PC machine.
//!
//! Intel 80386 PRM §§2.3, 5 and 6 define the register/address views. See
//! `backlog/docs/design/debugger.md` §§3–4 and 8–11. Guest bytes are enabled
//! for this interactive local session. No debugger writes reach the guest.
//! Continue polls the socket between 4096-step slices when no breakpoint is
//! armed. Armed breakpoints use exact one-step caps and compare linear PCs
//! before executing; neither Z0 nor Z1 patches memory or uses guest DR state.

#![forbid(unsafe_code)]

pub mod arch;

use arch::{RegisterId, WireRegisters, I386};
use assembly::{AssembledMachine, RunPolicy};
use cpu::Cpu;
use debug::memory::GuestMemory;
use debug::Debugger;
use gdbstub::common::Signal;
use gdbstub::conn::{Connection, ConnectionExt};
use gdbstub::stub::{run_blocking, DisconnectReason, GdbStub, SingleThreadStopReason};
use gdbstub::target::ext::{base, breakpoints, monitor_cmd};
use gdbstub::target::{Target, TargetError, TargetResult};
use machine::RunOutcome;
use std::collections::BTreeSet;
use std::net::{SocketAddr, TcpListener};
use std::{cell::Cell, rc::Rc};

/// Host/protocol failures; invalid guest reads are nonfatal RSP errors.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("gdb bind address must be loopback")]
    NonLoopback,
    #[error("gdb requires an interpreter CPU with debug registers")]
    UnsupportedCpu,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("gdb protocol: {0}")]
    Protocol(String),
    #[error("gdb execution: {0}")]
    Execution(String),
}

/// A listener that refuses non-loopback addresses before opening a socket.
pub struct Listener(TcpListener);

impl Listener {
    pub fn bind(address: SocketAddr) -> Result<Self, Error> {
        if !address.ip().is_loopback() {
            return Err(Error::NonLoopback);
        }
        Ok(Self(TcpListener::bind(address)?))
    }

    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        Ok(self.0.local_addr()?)
    }

    /// Accept one local client. The machine is stopped while waiting.
    pub fn accept(
        &self,
        assembled: &mut AssembledMachine,
        max_steps: u64,
    ) -> Result<SessionEnd, Error> {
        let (stream, _) = self.0.accept()?;
        serve(assembled, stream, max_steps)
    }
}

/// Detach lets the caller resume its usual run; kill leaves it stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Detached,
    Killed,
    Stopped(RunOutcome),
}

/// Run one connected interactive session on this thread.
/// Execution uses the assembled session runner so guest resets preserve
/// persistence and observation boundaries, just as an ordinary run does.
pub fn serve<T: ConnectionExt<Error = std::io::Error>>(
    assembled: &mut AssembledMachine,
    stream: T,
    max_steps: u64,
) -> Result<SessionEnd, Error> {
    if !assembled.machine.cpu().debug_can_step()
        || assembled.machine.cpu().debug_registers().is_none()
    {
        return Err(Error::UnsupportedCpu);
    }
    let mut debugger = Debugger::new();
    debugger.set_guest_content(true);
    let request = Rc::new(Cell::new(None));
    let stream = PreflightConnection {
        inner: stream,
        header: None,
        request: request.clone(),
    };
    let mut target = PcTarget {
        assembled,
        request,
        debugger,
        breakpoints: BTreeSet::new(),
        single_step: false,
        stopped_breakpoint: None,
        skip_breakpoint: None,
        max_steps,
        outcome: RunOutcome::RetiredCapReached,
    };
    let reason = GdbStub::new(stream)
        .run_blocking::<EventLoop<PreflightConnection<T>>>(&mut target)
        .map_err(|error| Error::Protocol(error.to_string()))?;
    Ok(match reason {
        DisconnectReason::Disconnect => SessionEnd::Detached,
        DisconnectReason::Kill => SessionEnd::Killed,
        DisconnectReason::TargetExited(_) | DisconnectReason::TargetTerminated(_) => {
            SessionEnd::Stopped(target.outcome)
        }
    })
}

struct PcTarget<'a> {
    assembled: &'a mut AssembledMachine,
    request: Rc<Cell<Option<(u32, usize)>>>,
    debugger: Debugger,
    // Keep Z0 and Z1 independent even when they name the same address.
    breakpoints: BTreeSet<(u32, bool)>,
    single_step: bool,
    stopped_breakpoint: Option<u32>,
    skip_breakpoint: Option<u32>,
    max_steps: u64,
    outcome: RunOutcome,
}

impl PcTarget<'_> {
    fn registers(&self) -> Result<WireRegisters, Error> {
        self.assembled
            .machine
            .cpu()
            .debug_registers()
            .as_ref()
            .map(WireRegisters::from)
            .ok_or(Error::UnsupportedCpu)
    }

    fn start(&mut self, single_step: bool, signal: Option<Signal>) -> Result<(), Error> {
        if signal.is_some() {
            return Err(Error::Protocol("signal injection is unsupported".into()));
        }
        self.single_step = single_step;
        self.skip_breakpoint = self.stopped_breakpoint.take();
        Ok(())
    }
}

impl Target for PcTarget<'_> {
    type Arch = I386;
    type Error = Error;

    #[inline(always)]
    fn base_ops(&mut self) -> base::BaseOps<'_, Self::Arch, Error> {
        base::BaseOps::SingleThread(self)
    }

    #[inline(always)]
    fn support_breakpoints(&mut self) -> Option<breakpoints::BreakpointsOps<'_, Self>> {
        Some(self)
    }

    #[inline(always)]
    fn support_monitor_cmd(&mut self) -> Option<monitor_cmd::MonitorCmdOps<'_, Self>> {
        Some(self)
    }
}

impl base::singlethread::SingleThreadBase for PcTarget<'_> {
    fn read_registers(&mut self, registers: &mut WireRegisters) -> TargetResult<(), Self> {
        *registers = self.registers().map_err(TargetError::Fatal)?;
        Ok(())
    }

    fn write_registers(&mut self, _: &WireRegisters) -> TargetResult<(), Self> {
        Err(TargetError::NonFatal)
    }

    fn read_addrs(&mut self, address: u32, data: &mut [u8]) -> TargetResult<usize, Self> {
        let registers = self
            .assembled
            .machine
            .cpu()
            .debug_registers()
            .ok_or(TargetError::NonFatal)?;
        let read = |address| self.assembled.machine.cpu().debug_read_physical(address);
        let memory = GuestMemory {
            registers: &registers,
            read_physical: &read,
        };
        // gdbstub streams large reads in chunks. Validate the complete
        // request before the first chunk can put any bytes on the wire.
        if let Some((start, count)) = self.request.take() {
            let last = u32::try_from(count.saturating_sub(1))
                .ok()
                .and_then(|offset| start.checked_add(offset))
                .ok_or(TargetError::NonFatal)?;
            for linear in start..=last {
                memory
                    .physical_byte(
                        memory
                            .walk(linear)
                            .map_err(|_| TargetError::NonFatal)?
                            .physical,
                    )
                    .map_err(|_| TargetError::NonFatal)?;
            }
        }
        let bytes = memory
            .linear_bytes(address, data.len())
            .map_err(|_| TargetError::NonFatal)?;
        data.copy_from_slice(&bytes);
        Ok(data.len())
    }

    fn write_addrs(&mut self, _: u32, _: &[u8]) -> TargetResult<(), Self> {
        Err(TargetError::NonFatal)
    }

    #[inline(always)]
    fn support_single_register_access(
        &mut self,
    ) -> Option<base::single_register_access::SingleRegisterAccessOps<'_, (), Self>> {
        Some(self)
    }

    #[inline(always)]
    fn support_resume(&mut self) -> Option<base::singlethread::SingleThreadResumeOps<'_, Self>> {
        Some(self)
    }
}

impl base::single_register_access::SingleRegisterAccess<()> for PcTarget<'_> {
    fn read_register(
        &mut self,
        _: (),
        id: RegisterId,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        if (16..32).contains(&id.0) {
            return Ok(0);
        }
        let registers = self.registers().map_err(TargetError::Fatal)?;
        buf[..4].copy_from_slice(&registers.0[id.0].to_le_bytes());
        Ok(4)
    }

    fn write_register(&mut self, _: (), _: RegisterId, _: &[u8]) -> TargetResult<(), Self> {
        Err(TargetError::NonFatal)
    }
}

impl base::singlethread::SingleThreadResume for PcTarget<'_> {
    fn resume(&mut self, signal: Option<Signal>) -> Result<(), Error> {
        self.start(false, signal)
    }

    #[inline(always)]
    fn support_single_step(
        &mut self,
    ) -> Option<base::singlethread::SingleThreadSingleStepOps<'_, Self>> {
        Some(self)
    }
}

impl base::singlethread::SingleThreadSingleStep for PcTarget<'_> {
    fn step(&mut self, signal: Option<Signal>) -> Result<(), Error> {
        self.start(true, signal)
    }
}

impl breakpoints::Breakpoints for PcTarget<'_> {
    #[inline(always)]
    fn support_sw_breakpoint(&mut self) -> Option<breakpoints::SwBreakpointOps<'_, Self>> {
        Some(self)
    }

    #[inline(always)]
    fn support_hw_breakpoint(&mut self) -> Option<breakpoints::HwBreakpointOps<'_, Self>> {
        Some(self)
    }
}

impl breakpoints::SwBreakpoint for PcTarget<'_> {
    fn add_sw_breakpoint(&mut self, address: u32, _: usize) -> TargetResult<bool, Self> {
        self.breakpoints.insert((address, false));
        Ok(true)
    }
    fn remove_sw_breakpoint(&mut self, address: u32, _: usize) -> TargetResult<bool, Self> {
        self.breakpoints.remove(&(address, false));
        Ok(true)
    }
}

impl breakpoints::HwBreakpoint for PcTarget<'_> {
    fn add_hw_breakpoint(&mut self, address: u32, _: usize) -> TargetResult<bool, Self> {
        self.breakpoints.insert((address, true));
        Ok(true)
    }
    fn remove_hw_breakpoint(&mut self, address: u32, _: usize) -> TargetResult<bool, Self> {
        self.breakpoints.remove(&(address, true));
        Ok(true)
    }
}

impl monitor_cmd::MonitorCmd for PcTarget<'_> {
    fn handle_monitor_cmd(
        &mut self,
        command: &[u8],
        mut out: monitor_cmd::ConsoleOutput<'_>,
    ) -> Result<(), Error> {
        match std::str::from_utf8(command) {
            Ok(command) => {
                let before = self.assembled.machine.virtual_time();
                let words: Vec<_> = command.split_whitespace().collect();
                let count = match words.as_slice() {
                    ["step"] => Some(1),
                    ["step", count] => count
                        .parse::<u64>()
                        .ok()
                        .filter(|count| (1..=1_000_000).contains(count)),
                    _ => None,
                };
                if let Some(count) = count {
                    let remaining = self.max_steps.saturating_sub(before);
                    if count > remaining {
                        gdbstub::output!(
                            out,
                            "error: step exceeds remaining --max-steps budget ({remaining})\n"
                        );
                        return Ok(());
                    }
                    let outcome = self
                        .assembled
                        .run_session(&RunPolicy::natural(Some(before + count), None))
                        .map_err(|error| Error::Execution(error.to_string()))?;
                    self.stopped_breakpoint = None;
                    let reply = self.debugger.execute(&mut self.assembled.machine, "pos");
                    gdbstub::output!(out, "{} stop={outcome:?}\n", reply.text.trim_end());
                    return Ok(());
                }
                let reply = self.debugger.execute(&mut self.assembled.machine, command);
                gdbstub::output!(out, "{}", reply.text);
                if before != self.assembled.machine.virtual_time() {
                    self.stopped_breakpoint = None;
                }
            }
            Err(_) => gdbstub::output!(out, "error: command must be UTF-8\n"),
        }
        Ok(())
    }
}

struct EventLoop<'a, T>(std::marker::PhantomData<(&'a (), T)>);

impl<'a, T: ConnectionExt<Error = std::io::Error>> run_blocking::BlockingEventLoop
    for EventLoop<'a, T>
{
    type Target = PcTarget<'a>;
    type Connection = T;
    type StopReason = SingleThreadStopReason<u32>;

    fn wait_for_stop_reason(
        target: &mut Self::Target,
        connection: &mut T,
    ) -> Result<
        run_blocking::Event<Self::StopReason>,
        run_blocking::WaitForStopReasonError<Error, std::io::Error>,
    > {
        use run_blocking::{Event, WaitForStopReasonError as WaitError};
        loop {
            if ConnectionExt::peek(connection)
                .map_err(WaitError::Connection)?
                .is_some()
            {
                let byte = ConnectionExt::read(connection).map_err(WaitError::Connection)?;
                return Ok(Event::IncomingData(byte));
            }
            let pc = target.registers().map_err(WaitError::Target)?.0[8];
            let skip = target.skip_breakpoint.take() == Some(pc);
            if !target.single_step && !skip {
                let hardware = target.breakpoints.contains(&(pc, true));
                if hardware || target.breakpoints.contains(&(pc, false)) {
                    target.stopped_breakpoint = Some(pc);
                    return Ok(Event::TargetStopped(if hardware {
                        SingleThreadStopReason::HwBreak(())
                    } else {
                        SingleThreadStopReason::SwBreak(())
                    }));
                }
            }
            if target.assembled.machine.virtual_time() >= target.max_steps {
                target.outcome = RunOutcome::RetiredCapReached;
                return Ok(Event::TargetStopped(SingleThreadStopReason::Exited(0)));
            }
            let slice = if target.single_step || !target.breakpoints.is_empty() {
                1
            } else {
                4096
            };
            let cap = target
                .assembled
                .machine
                .virtual_time()
                .saturating_add(slice)
                .min(target.max_steps);
            target.outcome = target
                .assembled
                .run_session(&RunPolicy::natural(Some(cap), None))
                .map_err(|error| WaitError::Target(Error::Execution(error.to_string())))?;
            if target.outcome != RunOutcome::RetiredCapReached {
                return Ok(Event::TargetStopped(SingleThreadStopReason::Exited(0)));
            }
            if target.single_step {
                return Ok(Event::TargetStopped(SingleThreadStopReason::DoneStep));
            }
        }
    }

    fn on_interrupt(_: &mut Self::Target) -> Result<Option<Self::StopReason>, Error> {
        Ok(Some(SingleThreadStopReason::Signal(Signal::SIGINT)))
    }
}

// The target's read_addrs hook receives only a chunk, not the requested length.
// Remember the m header at the transport boundary; gdbstub still validates the
// checksum and command before invoking the target.
struct PreflightConnection<T> {
    inner: T,
    header: Option<Vec<u8>>,
    request: Rc<Cell<Option<(u32, usize)>>>,
}

impl<T: Connection<Error = std::io::Error>> Connection for PreflightConnection<T> {
    type Error = std::io::Error;
    fn write(&mut self, byte: u8) -> Result<(), Self::Error> {
        self.inner.write(byte)
    }
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        self.inner.write_all(bytes)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
    fn on_session_start(&mut self) -> Result<(), Self::Error> {
        self.inner.on_session_start()
    }
}

impl<T: ConnectionExt<Error = std::io::Error>> ConnectionExt for PreflightConnection<T> {
    fn read(&mut self) -> Result<u8, Self::Error> {
        let byte = self.inner.read()?;
        match byte {
            b'$' => {
                self.header = Some(Vec::new());
                self.request.set(None);
            }
            b'#' => {
                if let Some(header) = self.header.take() {
                    let range = (|| {
                        let text = std::str::from_utf8(&header)
                            .ok()?
                            .strip_prefix('m')?
                            .replace(['x', 'X'], "0");
                        let mut fields = text.split(',');
                        Some((
                            match fields.next()? {
                                "" => 0,
                                address => u32::from_str_radix(address, 16).ok()?,
                            },
                            usize::from_str_radix(fields.next()?, 16).ok()?,
                        ))
                    })();
                    self.request.set(range);
                }
            }
            _ => {
                if let Some(header) = &mut self.header {
                    header.push(byte);
                }
            }
        }
        Ok(byte)
    }
    fn peek(&mut self) -> Result<Option<u8>, Self::Error> {
        self.inner.peek()
    }
}
