// SPDX-License-Identifier: AGPL-3.0-or-later
//! Window-independent controls for a session owned by its emulation thread.
//! Publications describe the machine without lending it to the window;
//! see backlog/docs/architecture.md § Contracts and ownership.

use crate::meter::{RateMeter, Sample};
use machine_view::{
    pacing::Speed,
    presentation::Presentation,
    threaded::{SessionCommand, SessionSnapshot, SessionUpdate, ThreadError},
    Session, ThreadedSession,
};
use std::{
    collections::BTreeSet,
    error::Error,
    io::Write,
    sync::mpsc::{Receiver, TryRecvError},
    time::Duration,
};
use unemu_core_api::ResetKind;
use winit::{
    event::{ElementState, MouseButton},
    keyboard::KeyCode,
};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

type SnapshotReply = Receiver<std::result::Result<SessionSnapshot, ThreadError>>;

// A command reply marks a boundary that an older, coalesced publication cannot cross.
struct PublicationBarrier {
    reply: SnapshotReply,
    after: Option<std::time::Duration>,
}

impl PublicationBarrier {
    fn accepts(
        pending: &mut Option<Self>,
        snapshot: &SessionSnapshot,
    ) -> std::result::Result<bool, ThreadError> {
        let Some(barrier) = pending else {
            return Ok(true);
        };
        if barrier.after.is_none() {
            match barrier.reply.try_recv() {
                Ok(result) => barrier.after = Some(result?.elapsed),
                Err(TryRecvError::Empty) => return Ok(false),
                Err(TryRecvError::Disconnected) => return Err(ThreadError::Disconnected),
            }
        }
        if snapshot.elapsed < barrier.after.unwrap() {
            return Ok(false);
        }
        *pending = None;
        Ok(true)
    }
}

pub struct Controller {
    session: Option<ThreadedSession>,
    pub snapshot: SessionSnapshot,
    pub paused: bool,
    startup_speed: Speed,
    unlimited: bool,
    focused: bool,
    keys: BTreeSet<KeyCode>,
    swallowed: BTreeSet<KeyCode>,
    transport_error: Option<ThreadError>,
    resets: Vec<Receiver<std::result::Result<(), ThreadError>>>,
    pointer_blocked: bool,
    pointer_inside: bool,
    capture_requested: bool,
    capture_pending: Option<PublicationBarrier>,
    selected_speed: Speed,
    fast_forward: bool,
    speed_pending: Option<PublicationBarrier>,
    pointer_pending: Vec<SessionCommand>,
    pointer_release: Option<Receiver<std::result::Result<SessionSnapshot, ThreadError>>>,
    meter: RateMeter,
    metered: Speed,
}

impl Controller {
    pub fn new<F, W>(factory: F, speed: Speed, wake: W) -> Result<Self>
    where
        F: FnOnce(&mut Vec<u8>) -> Result<Session> + Send + 'static,
        W: Fn() + Send + 'static,
    {
        let session = ThreadedSession::spawn(factory, wake)?;
        let snapshot = session.request(SessionCommand::Snapshot)?.recv()??;
        Ok(Self {
            meter: RateMeter::new(snapshot.clock),
            metered: snapshot.effective_speed,
            capture_requested: snapshot.pointer_captured,
            snapshot,
            session: Some(session),
            paused: false,
            startup_speed: speed,
            unlimited: false,
            focused: true,
            keys: BTreeSet::new(),
            swallowed: BTreeSet::new(),
            transport_error: None,
            resets: Vec::new(),
            pointer_blocked: false,
            pointer_inside: false,
            capture_pending: None,
            selected_speed: speed,
            fast_forward: false,
            speed_pending: None,
            pointer_pending: Vec::new(),
            pointer_release: None,
        })
    }

    fn threaded(&self) -> &ThreadedSession {
        self.session
            .as_ref()
            .expect("commands require a live session")
    }

    pub fn send(&mut self, command: SessionCommand) {
        let speed_changed = match &command {
            SessionCommand::Speed(speed) => {
                let changed = self.selected_speed != *speed;
                self.selected_speed = *speed;
                changed
            }
            SessionCommand::FastForward(held) => {
                let changed = self.fast_forward != *held;
                self.fast_forward = *held;
                changed
            }
            _ => false,
        };
        let capture = match &command {
            SessionCommand::PointerInside(inside) => {
                self.pointer_inside = *inside;
                None
            }
            SessionCommand::Focus(false) | SessionCommand::Paused(true) => {
                self.pointer_inside = false;
                Some(false)
            }
            SessionCommand::ReleasePointer => Some(false),
            SessionCommand::RecapturePointer => Some(true),
            SessionCommand::MouseButton(_, ElementState::Pressed)
                if self.pointer_inside && !self.snapshot.aims && self.snapshot.running =>
            {
                Some(true)
            }
            _ => None,
        };
        if let Some(session) = &self.session {
            if let Err(error) = session.send(command) {
                self.transport_error.get_or_insert(error);
                return;
            }
            if speed_changed {
                self.meter.reset();
                self.speed_pending = self.publication_barrier();
            }
            if let Some(captured) = capture {
                self.capture_requested = captured;
                self.capture_pending = self.publication_barrier();
            }
        }
    }

    fn publication_barrier(&mut self) -> Option<PublicationBarrier> {
        match self.threaded().request(SessionCommand::Snapshot) {
            Ok(reply) => Some(PublicationBarrier { reply, after: None }),
            Err(error) => {
                self.transport_error.get_or_insert(error);
                None
            }
        }
    }

    pub fn take_update(&mut self, warnings: &mut impl Write) -> Result<Option<SessionUpdate>> {
        let update = self.threaded().take_update();
        if let Some(update) = &update {
            write!(warnings, "{}", update.warnings)?;
            self.observe(&update.snapshot);
        }
        if let Some(error) = self.snapshot.error.clone().or(self.transport_error.take()) {
            writeln!(warnings, "machine stopped: {error}")?;
            return Err(error.into());
        }
        self.poll_replies(warnings)?;
        Ok(update)
    }

    pub fn elapsed(&self) -> Duration {
        self.threaded().elapsed()
    }

    pub fn take_picture_at(&self, now: Duration) -> Option<Presentation> {
        self.threaded().take_picture_at(now)
    }

    pub fn presentation_active(&self) -> bool {
        self.snapshot.running && !self.paused && !self.snapshot.paused && !self.snapshot.occluded
    }

    pub fn presented(&mut self, serial: Option<u64>) {
        self.meter.presented(serial);
    }

    pub fn speed_percent(&self) -> Option<u64> {
        self.meter.reading().map(|reading| reading.speed_percent)
    }

    fn observe(&mut self, snapshot: &SessionSnapshot) {
        match PublicationBarrier::accepts(&mut self.capture_pending, snapshot) {
            Ok(true) => self.capture_requested = snapshot.pointer_captured,
            Ok(false) => {}
            Err(error) => {
                self.transport_error.get_or_insert(error);
            }
        }
        let metering = PublicationBarrier::accepts(&mut self.speed_pending, snapshot)
            .unwrap_or_else(|error| {
                self.transport_error.get_or_insert(error);
                false
            });
        if snapshot.effective_speed != self.metered
            || snapshot.ticks < self.snapshot.ticks
            || !snapshot.running
            || snapshot.paused
            || snapshot.occluded
        {
            self.meter.reset();
        }
        self.metered = snapshot.effective_speed;
        if metering && snapshot.running && !snapshot.paused && !snapshot.occluded {
            self.meter.observe(Sample {
                elapsed: snapshot.elapsed,
                ticks: snapshot.ticks.0,
            });
        }
        self.snapshot = snapshot.clone();
    }

    fn poll_replies(&mut self, warnings: &mut impl Write) -> Result<()> {
        let mut pending = Vec::new();
        for reply in self.resets.drain(..) {
            match reply.try_recv() {
                Ok(result) => {
                    result?;
                    writeln!(warnings, "machine reset")?;
                }
                Err(TryRecvError::Empty) => pending.push(reply),
                Err(TryRecvError::Disconnected) => return Err(ThreadError::Disconnected.into()),
            }
        }
        self.resets = pending;
        if let Some(reply) = self.pointer_release.take() {
            match reply.try_recv() {
                Ok(result) => {
                    self.snapshot.pointer_captured = result?.pointer_captured;
                    self.pointer_blocked = false;
                    for command in std::mem::take(&mut self.pointer_pending) {
                        self.send(command);
                    }
                }
                Err(TryRecvError::Empty) => self.pointer_release = Some(reply),
                Err(TryRecvError::Disconnected) => return Err(ThreadError::Disconnected.into()),
            }
        }
        Ok(())
    }

    pub fn wants_capture(&self) -> bool {
        self.snapshot.pointer_captured && self.capture_requested && !self.pointer_blocked
    }

    /// The barrier prevents another capture click from overtaking a failed grab.
    pub fn grab_failed(&mut self) -> Result<()> {
        self.pointer_blocked = true;
        self.send(SessionCommand::ReleasePointer);
        self.pointer_release = Some(self.threaded().request(SessionCommand::Snapshot)?);
        Ok(())
    }

    pub fn key(
        &mut self,
        key: KeyCode,
        state: ElementState,
        warnings: &mut impl Write,
    ) -> Result<bool> {
        if self.session.is_none() {
            return Ok(false);
        }
        self.route_key(key, state, warnings)
    }

    fn route_key(
        &mut self,
        key: KeyCode,
        state: ElementState,
        warnings: &mut impl Write,
    ) -> Result<bool> {
        use KeyCode::*;
        let fresh = if state == ElementState::Pressed {
            self.keys.insert(key)
        } else if self.keys.remove(&key) {
            false
        } else {
            return Ok(false);
        };
        if self.swallowed.contains(&key) {
            if state == ElementState::Released {
                self.swallowed.remove(&key);
                if key == KeyT {
                    self.send(SessionCommand::FastForward(false));
                }
            }
            return Ok(false);
        }
        if state == ElementState::Pressed && !fresh {
            return Ok(false);
        }
        let control = [ControlLeft, ControlRight]
            .iter()
            .any(|k| self.keys.contains(k));
        let alt = [AltLeft, AltRight].iter().any(|k| self.keys.contains(k));
        let command = cfg!(target_os = "macos")
            && [SuperLeft, SuperRight]
                .iter()
                .any(|k| self.keys.contains(k));
        if state == ElementState::Released
            && matches!(
                key,
                ControlLeft | ControlRight | AltLeft | AltRight | SuperLeft | SuperRight
            )
            && !(control && alt || command)
        {
            self.send(SessionCommand::FastForward(false));
        }
        let command_chord = command
            && (matches!(key, KeyT | KeyU)
                || (key == KeyG && self.capture_requested && !self.pointer_blocked));
        if fresh
            && (command_chord
                || (control && alt && matches!(key, KeyR | KeyP | KeyQ | KeyT | KeyU)))
        {
            self.swallowed.insert(key);
            match key {
                KeyG => self.send(SessionCommand::ReleasePointer),
                KeyT => self.send(SessionCommand::FastForward(true)),
                KeyU => {
                    self.unlimited = !self.unlimited;
                    self.send(SessionCommand::Speed(if self.unlimited {
                        Speed::Unlimited
                    } else {
                        self.startup_speed
                    }));
                }
                KeyR => {
                    self.send(SessionCommand::ReleasePointer);
                    let reply = self
                        .threaded()
                        .request(|reply| SessionCommand::Reset(ResetKind::Soft, reply))?;
                    self.resets.push(reply);
                }
                KeyP => {
                    self.paused = !self.paused;
                    self.meter.reset();
                    self.send(SessionCommand::Paused(self.paused));
                    if !self.paused {
                        self.send(SessionCommand::Focus(self.focused));
                    }
                    writeln!(
                        warnings,
                        "{}",
                        if self.paused { "paused" } else { "resumed" }
                    )?;
                }
                KeyQ => {
                    self.close(warnings)?;
                    return Ok(true);
                }
                _ => {}
            }
        } else if self.focused && (!self.paused || state == ElementState::Released) {
            self.send(SessionCommand::Key(key, state));
        }
        Ok(false)
    }

    /// The machine name, then the speed label when it is not 100% and the
    /// measured rates of the last full second; only `paused` while paused.
    pub fn window_title(&self, name: &str) -> String {
        let speed = self.snapshot.effective_speed;
        let mut fields = Vec::new();
        if self.paused {
            fields.push("paused".to_owned());
        } else {
            // "set" keeps a selected 200% apart from a measured 200% beside it.
            match speed {
                Speed::Normal => {}
                Speed::Unlimited => fields.push("unlimited".to_owned()),
                _ => fields.push(format!("set {}", speed.label())),
            }
            if let Some(reading) = self.meter.reading() {
                fields.push(reading.to_string());
            }
        }
        if fields.is_empty() {
            name.to_owned()
        } else {
            format!("{name} — {}", fields.join(" · "))
        }
    }

    #[cfg(target_os = "macos")]
    pub fn modifiers_changed(&mut self, modifiers: winit::keyboard::ModifiersState) {
        // macOS can report Command release without a keyboard event.
        if !modifiers.super_key() {
            for key in [KeyCode::SuperLeft, KeyCode::SuperRight] {
                if self.keys.remove(&key) {
                    self.send(SessionCommand::Key(key, ElementState::Released));
                }
            }
            if !(modifiers.control_key() && modifiers.alt_key()) {
                self.send(SessionCommand::FastForward(false));
            }
        }
    }

    pub fn focus(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.send(SessionCommand::FastForward(false));
            self.keys.clear();
            self.swallowed.clear();
        }
        self.send(SessionCommand::Focus(focused && !self.paused));
    }

    pub fn occlude(&mut self, occluded: bool) {
        if occluded {
            self.meter.reset();
        }
        self.send(SessionCommand::Occluded(occluded));
        if occluded {
            self.send(SessionCommand::ReleasePointer);
            self.send(SessionCommand::DiscardAudio);
        }
    }

    fn pointer_command(&mut self, command: SessionCommand) {
        if self.pointer_blocked {
            self.pointer_pending.push(command);
        } else {
            self.send(command);
        }
    }

    pub fn pointer(&mut self, position: Option<(u16, u16)>) {
        self.pointer_command(SessionCommand::PointerInside(position.is_some()));
        if !self.paused {
            self.pointer_command(SessionCommand::PointerAt(position));
        }
    }

    pub fn button(&mut self, button: MouseButton, state: ElementState) {
        if !self.paused && self.focused {
            self.pointer_command(SessionCommand::MouseButton(button, state));
        }
    }

    pub fn motion(&mut self, dx: f64, dy: f64) {
        if !self.paused && self.focused {
            self.pointer_command(SessionCommand::MouseMotion(dx, dy));
        }
    }

    pub fn close(&mut self, warnings: &mut impl Write) -> Result<()> {
        self.close_with_barrier(warnings, |_, _| {})
    }

    fn close_with_barrier(
        &mut self,
        warnings: &mut impl Write,
        after_barrier: impl FnOnce(&ThreadedSession, &Option<SessionSnapshot>),
    ) -> Result<()> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        // No advance may start after the barrier: FinishReport only carries
        // finalization errors, which can hide an intervening worker failure.
        let _ = session.send(SessionCommand::Occluded(true));
        // Shutdown is allowed to wait: retain a worker error even when close
        // wins the race against its publication's window event.
        let snapshot = session
            .request(SessionCommand::Snapshot)
            .ok()
            .and_then(|reply| reply.recv().ok())
            .and_then(|result| result.ok());
        after_barrier(&session, &snapshot);
        let report = session.finish();
        write!(warnings, "{}", report.warnings)?;
        let replies = self.poll_replies(warnings);
        let worker_error = snapshot
            .and_then(|snapshot| snapshot.error)
            .or_else(|| self.snapshot.error.clone())
            .or(self.transport_error.take());
        if let Some(error) = worker_error {
            if let Err(finish_error) = &report.result {
                if *finish_error != error {
                    writeln!(warnings, "finish: {finish_error}")?;
                }
            }
            return Err(error.into());
        }
        report.result?;
        replies?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
