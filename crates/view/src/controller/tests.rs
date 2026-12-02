// SPDX-License-Identifier: AGPL-3.0-or-later
//! Controls and worker ownership tested without windows or audio devices.

use super::*;
use std::{
    io::{Read, Write},
    rc::Rc,
    sync::{Arc, Mutex},
    thread::ThreadId,
    time::Duration,
};
use unemu_core_api::{
    test_support::{MemoryContent, MemoryStorage},
    Content, ContentSource, Core, CreateRequest, DisplayId, Error, ErrorKind, Finished, Frame,
    InputEvent, Key, KeyState, Machine, MachineDescription, MediaAction, Message, NewMedium,
    OfferedContent, Outputs, PortId, RunLimit, SlotId, SlotState, Status, Stop, Ticks,
};
use unemu_test_core::{TestCore, BATTERY_RECORD};
use winit::{
    event::ElementState::{Pressed, Released},
    keyboard::KeyCode::*,
};

#[derive(Default)]
struct Trace {
    inputs: Vec<InputEvent>,
    resets: Vec<ResetKind>,
    media: Vec<(SlotId, MediaAction)>,
    finishes: usize,
    dropped: bool,
    durable: Option<Vec<u8>>,
    record_open: bool,
    fail_after_barrier: bool,
    late_runs: usize,
}

struct Probe {
    inner: Box<dyn Machine>,
    storage: MemoryStorage,
    trace: Arc<Mutex<Trace>>,
    owner: ThreadId,
    panic_on_run: bool,
    fail_finish: bool,
}

impl Drop for Probe {
    fn drop(&mut self) {
        assert_eq!(self.owner, std::thread::current().id());
        let mut trace = self.trace.lock().unwrap();
        trace.dropped = true;
        trace.durable = self.storage.durable(BATTERY_RECORD);
        trace.record_open = self.storage.is_open(BATTERY_RECORD);
    }
}

impl Machine for Probe {
    fn description(&self) -> &MachineDescription {
        self.inner.description()
    }
    fn now(&self) -> Ticks {
        self.inner.now()
    }
    fn steps(&self) -> u64 {
        self.inner.steps()
    }
    fn status(&self) -> Status {
        self.inner.status()
    }
    fn run(&mut self, limit: RunLimit) -> std::result::Result<Stop, Error> {
        assert_eq!(self.owner, std::thread::current().id());
        assert!(!self.panic_on_run, "scripted worker panic");
        let mut trace = self.trace.lock().unwrap();
        if trace.fail_after_barrier {
            trace.late_runs += 1;
            return Err(Error::new(ErrorKind::Usage, "failure after close barrier"));
        }
        drop(trace);
        self.inner.run(limit)
    }
    fn frame(&mut self, display: DisplayId) -> std::result::Result<Frame<'_>, Error> {
        if self.inner.now() == Ticks(0) {
            return Err(Error::new(ErrorKind::Usage, "no completed picture"));
        }
        self.inner.frame(display)
    }
    fn drain_audio(&mut self, out: &mut Vec<[i16; 2]>) -> std::result::Result<(), Error> {
        self.inner.drain_audio(out)
    }
    fn set_outputs(&mut self, outputs: Outputs) {
        self.inner.set_outputs(outputs);
    }
    fn input(&mut self, event: InputEvent) -> std::result::Result<(), Error> {
        assert_eq!(self.owner, std::thread::current().id());
        self.trace.lock().unwrap().inputs.push(event.clone());
        self.inner.input(event)
    }
    fn slot_states(&mut self) -> Vec<SlotState> {
        self.inner.slot_states()
    }
    fn add_medium(
        &mut self,
        slot: SlotId,
        medium: NewMedium<'_>,
    ) -> std::result::Result<usize, Error> {
        self.inner.add_medium(slot, medium)
    }
    fn change_medium(
        &mut self,
        slot: SlotId,
        action: MediaAction,
    ) -> std::result::Result<(), Error> {
        self.trace.lock().unwrap().media.push((slot, action));
        self.inner.change_medium(slot, action)
    }
    fn reset(&mut self, kind: ResetKind) -> std::result::Result<(), Error> {
        self.trace.lock().unwrap().resets.push(kind);
        self.inner.reset(kind)
    }
    fn state_identity(&self) -> Option<String> {
        self.inner.state_identity()
    }
    fn save_state(&mut self, out: &mut dyn Write) -> std::result::Result<(), Error> {
        self.inner.save_state(out)
    }
    fn load_state(&mut self, input: &mut dyn Read) -> std::result::Result<(), Error> {
        self.inner.load_state(input)
    }
    fn finish(&mut self) -> std::result::Result<Finished, Error> {
        assert_eq!(self.owner, std::thread::current().id());
        self.trace.lock().unwrap().finishes += 1;
        let finished = self.inner.finish()?;
        // Automatic battery checkpoints must not consume a finish-only failure.
        if self.fail_finish {
            Err(Error::new(ErrorKind::StorageUncertain, "finish failed"))
        } else {
            Ok(finished)
        }
    }
    fn drain_messages(&mut self, out: &mut Vec<Message>) {
        self.inner.drain_messages(out);
    }
}

struct Source(Vec<u8>);
impl ContentSource for Source {
    fn open(&self, _: &[u8; 32], size: u64) -> std::result::Result<Content, Error> {
        assert_eq!(size, self.0.len() as u64);
        Ok(Content::Bytes(self.0.clone()))
    }
}

fn controller(extra: &str, speed: Speed) -> (Controller, Arc<Mutex<Trace>>, Receiver<()>) {
    let trace = Arc::new(Mutex::new(Trace::default()));
    let observed = trace.clone();
    let script = format!("unemu-test-core 1\nclock 6000\nframe 100\nkeyboard 0\npointer 1 3\npad 2 up,down,left,right,a,b,x,y,l,r,start,select\nresets soft,hard\nsaved-state\n{extra}\n");
    let script = if extra.contains("# pad-only") {
        script.replace("keyboard 0\n", "")
    } else {
        script
    };
    let script = if extra.contains("# absolute") {
        script.replace("pointer 1 3", "absolute 1 3")
    } else {
        script
    };
    let (wake, wakes) = std::sync::mpsc::channel();
    let controller = Controller::new(
        move |warnings| {
            assert_eq!(std::thread::current().name(), Some("emulation"));
            writeln!(warnings, "factory diagnostic")?;
            let storage = MemoryStorage::new();
            let source = Source(script.into_bytes());
            let identified = TestCore
                .identify(&OfferedContent::new(
                    "test.utc",
                    [1; 32],
                    source.0.len() as u64,
                    &MemoryContent::new(source.0.clone()),
                ))?
                .unwrap();
            let inner = TestCore.create(&CreateRequest::new(
                identified.platform,
                identified.config.as_document(),
                &source,
                Rc::new(storage.clone()),
            ))?;
            let fail_finish = source.0.windows(11).any(|s| s == b"fail-finish");
            let panic_on_run = source.0.windows(9).any(|s| s == b"panic-run");
            let machine = Probe {
                inner,
                storage,
                trace: observed,
                owner: std::thread::current().id(),
                panic_on_run,
                fail_finish,
            };
            let mut session = Session::new(
                Box::new(machine) as Box<dyn Machine>,
                DisplayId(0),
                warnings,
            )?;
            session.select_speed(speed, Duration::ZERO);
            session.occlusion_changed(true, Duration::ZERO);
            session
                .audio
                .refuse_device("tests never open an audio device");
            Ok(session)
        },
        speed,
        move || {
            let _ = wake.send(());
        },
    )
    .unwrap();
    (controller, trace, wakes)
}

fn sync(c: &mut Controller) -> SessionSnapshot {
    let snapshot = c
        .threaded()
        .request(SessionCommand::Snapshot)
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    c.observe(&snapshot);
    snapshot
}

fn next_update(
    c: &mut Controller,
    wakes: &Receiver<()>,
    warnings: &mut impl Write,
) -> Result<SessionUpdate> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(update) = c.take_update(warnings)? {
            return Ok(update);
        }
        wakes.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))?;
    }
}

fn key(c: &mut Controller, key: KeyCode, state: ElementState) -> bool {
    c.key(key, state, &mut Vec::new()).unwrap()
}

fn chord(c: &mut Controller, keycode: KeyCode) -> bool {
    key(c, ControlLeft, Pressed);
    key(c, AltLeft, Pressed);
    let quit = key(c, keycode, Pressed);
    key(c, keycode, Released);
    key(c, AltLeft, Released);
    key(c, ControlLeft, Released);
    quit
}

#[test]
fn physical_keys_reach_worker_once_in_order() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    for (code, state) in [
        (KeyB, Pressed),
        (KeyB, Pressed),
        (KeyB, Released),
        (KeyB, Released),
        (ArrowUp, Pressed),
        (ArrowUp, Released),
    ] {
        key(&mut c, code, state);
    }
    sync(&mut c);
    let inputs = &trace.lock().unwrap().inputs;
    assert_eq!(
        inputs
            .iter()
            .filter(|event| **event == InputEvent::key(PortId(0), Key::B, KeyState::Pressed))
            .count(),
        1
    );
    assert_eq!(
        inputs
            .iter()
            .filter(|event| **event == InputEvent::key(PortId(0), Key::B, KeyState::Released))
            .count(),
        1
    );
}

#[test]
fn pointer_capture_motion_and_release_keep_session_policy() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    c.button(MouseButton::Left, Pressed);
    assert!(!sync(&mut c).pointer_captured);
    c.pointer(Some((100, 100)));
    c.button(MouseButton::Left, Pressed);
    c.button(MouseButton::Left, Released);
    assert!(sync(&mut c).pointer_captured);
    c.motion(3.0, 2.0);
    chord(&mut c, KeyG);
    assert!(!sync(&mut c).pointer_captured);
    c.motion(100.0, 100.0);
    sync(&mut c);
    let inputs = &trace.lock().unwrap().inputs;
    assert!(
        inputs.contains(&InputEvent::pointer_motion(PortId(1), 3, -2)),
        "{inputs:?}"
    );
    assert!(!inputs.contains(&InputEvent::pointer_motion(PortId(1), 100, -100)));
    assert!(!format!("{inputs:?}").contains("PointerButton"));
    for state in [KeyState::Pressed, KeyState::Released] {
        assert!(!inputs.contains(&InputEvent::key(PortId(0), Key::G, state)));
    }
}

#[test]
fn failed_grab_withholds_pointer_until_release_barrier_answers() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    c.pointer(Some((1, 1)));
    c.button(MouseButton::Left, Pressed);
    assert!(sync(&mut c).pointer_captured);
    c.grab_failed().unwrap();
    c.button(MouseButton::Left, Released);
    c.motion(55.0, 66.0);
    assert!(!sync(&mut c).pointer_captured);
    c.poll_replies(&mut Vec::new()).unwrap();
    assert!(!c.pointer_blocked);
    c.button(MouseButton::Left, Pressed);
    assert!(sync(&mut c).pointer_captured);
    assert!(!trace
        .lock()
        .unwrap()
        .inputs
        .contains(&InputEvent::pointer_motion(PortId(1), 55, -66)));
}

#[test]
fn pause_focus_occlusion_and_resume_are_independent_commands() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    c.pointer(Some((1, 1)));
    c.button(MouseButton::Left, Pressed);
    chord(&mut c, KeyP);
    assert!(sync(&mut c).paused);
    let start = trace.lock().unwrap().inputs.len();
    key(&mut c, KeyB, Pressed);
    key(&mut c, KeyB, Released);
    c.motion(3.0, 2.0);
    c.button(MouseButton::Left, Pressed);
    sync(&mut c);
    let after_pause = trace.lock().unwrap().inputs[start..].to_vec();
    assert!(!after_pause.contains(&InputEvent::key(PortId(0), Key::B, KeyState::Pressed)));
    assert!(!after_pause.contains(&InputEvent::pointer_motion(PortId(1), 3, -2)));
    c.occlude(false);
    assert!(sync(&mut c).paused);
    chord(&mut c, KeyP);
    let snapshot = sync(&mut c);
    assert!(!snapshot.paused && !snapshot.occluded);
    c.focus(false);
    assert!(!sync(&mut c).pointer_captured);
    c.focus(true);
    key(&mut c, KeyP, Pressed);
    assert!(!c.paused);
}

#[test]
fn reset_reply_preserves_pause_and_reports_success_once() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    chord(&mut c, KeyP);
    chord(&mut c, KeyR);
    assert!(sync(&mut c).paused);
    let mut warnings = Vec::new();
    c.poll_replies(&mut warnings).unwrap();
    c.poll_replies(&mut warnings).unwrap();
    assert_eq!(warnings, b"machine reset\n");
    assert_eq!(trace.lock().unwrap().resets, [ResetKind::Soft]);
}

#[test]
fn hold_toggle_modifiers_and_repeats_preserve_each_startup_speed() {
    for speed in Speed::ALL {
        let (mut c, _, _) = controller("", speed);
        for code in [ControlLeft, AltLeft, KeyT, KeyT] {
            key(&mut c, code, Pressed);
        }
        assert_eq!(sync(&mut c).effective_speed, Speed::Unlimited);
        key(&mut c, KeyU, Pressed);
        key(&mut c, KeyU, Pressed);
        key(&mut c, KeyU, Released);
        key(&mut c, KeyT, Released);
        assert_eq!(sync(&mut c).effective_speed, Speed::Unlimited);
        chord(&mut c, KeyU);
        assert_eq!(sync(&mut c).effective_speed, speed);
        for code in [ControlLeft, AltLeft, KeyT] {
            key(&mut c, code, Pressed);
        }
        assert_eq!(sync(&mut c).effective_speed, Speed::Unlimited);
        key(&mut c, AltLeft, Released);
        assert_eq!(sync(&mut c).effective_speed, speed);
        c.focus(false);
        c.focus(true);
        key(&mut c, KeyT, Released);
        key(&mut c, KeyT, Pressed);
        assert_eq!(sync(&mut c).effective_speed, speed);
    }
}

#[test]
fn held_guest_letter_cannot_become_a_chord_and_chord_letters_are_swallowed() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    key(&mut c, KeyP, Pressed);
    for code in [ControlLeft, AltLeft, KeyP] {
        key(&mut c, code, Pressed);
    }
    assert!(!c.paused);
    c.focus(false);
    c.focus(true);
    chord(&mut c, KeyT);
    chord(&mut c, KeyU);
    sync(&mut c);
    let inputs = &trace.lock().unwrap().inputs;
    for letter in [Key::T, Key::U] {
        for state in [KeyState::Pressed, KeyState::Released] {
            assert!(!inputs.contains(&InputEvent::key(PortId(0), letter, state)));
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn command_chords_and_modifier_notification_keep_macos_controls() {
    let (mut c, _, _) = controller("", Speed::Double);
    key(&mut c, SuperLeft, Pressed);
    key(&mut c, KeyT, Pressed);
    assert_eq!(sync(&mut c).effective_speed, Speed::Unlimited);
    c.modifiers_changed(winit::keyboard::ModifiersState::empty());
    assert_eq!(sync(&mut c).effective_speed, Speed::Double);
    key(&mut c, KeyT, Released);
    c.pointer(Some((1, 1)));
    c.button(MouseButton::Left, Pressed);
    assert!(sync(&mut c).pointer_captured);
    key(&mut c, SuperLeft, Pressed);
    key(&mut c, KeyG, Pressed);
    assert!(!sync(&mut c).pointer_captured);
}

#[test]
fn close_and_quit_finish_once_on_worker_even_while_paused() {
    for quit in [false, true] {
        let (mut c, trace, _) = controller("battery", Speed::Normal);
        chord(&mut c, KeyP);
        if quit {
            assert!(chord(&mut c, KeyQ));
        } else {
            c.close(&mut Vec::new()).unwrap();
        }
        c.close(&mut Vec::new()).unwrap();
        let trace = trace.lock().unwrap();
        assert_eq!(trace.finishes, 1);
        assert!(trace.dropped);
        assert!(!trace.record_open);
        assert!(trace.durable.as_ref().unwrap().ends_with(b"1\n"));
    }
}

#[test]
fn failed_finish_returns_error_without_retry() {
    let (mut c, trace, _) = controller("battery\n# fail-finish", Speed::Normal);
    assert!(c
        .close(&mut Vec::new())
        .unwrap_err()
        .to_string()
        .contains("finish failed"));
    c.close(&mut Vec::new()).unwrap();
    assert_eq!(trace.lock().unwrap().finishes, 1);
}

fn wait_for(
    c: &mut Controller,
    wakes: &Receiver<()>,
    predicate: impl std::ops::Fn(&SessionSnapshot) -> bool,
) -> SessionSnapshot {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = c
            .threaded()
            .request(SessionCommand::Snapshot)
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not publish the expected state"
        );
        wakes.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

#[test]
fn worker_advances_and_publishes_without_a_window_tick() {
    let (mut c, _, wakes) = controller("at 10 halt", Speed::Normal);
    assert_eq!(sync(&mut c).ticks, Ticks(0));
    c.occlude(false);
    let snapshot = wait_for(&mut c, &wakes, |s| s.halted);
    assert!(snapshot.ticks.0 >= 10);
    let update = next_update(&mut c, &wakes, &mut Vec::new()).unwrap();
    assert!(matches!(
        update.picture,
        machine_view::threaded::PictureUpdate::Replace(_)
    ));
}

#[test]
fn worker_error_is_reported_by_update_and_by_close_before_its_event() {
    for read_update in [false, true] {
        let (mut c, _, wakes) = controller("at 10 fail scripted failure", Speed::Normal);
        c.occlude(false);
        wait_for(&mut c, &wakes, |s| s.error.is_some());
        if read_update {
            let mut warnings = Vec::new();
            assert!(next_update(&mut c, &wakes, &mut warnings).is_err());
            assert!(String::from_utf8(warnings)
                .unwrap()
                .contains("machine stopped: "));
        }
        assert!(c
            .close(&mut Vec::new())
            .unwrap_err()
            .to_string()
            .contains("scripted failure"));
    }
}

#[test]
fn worker_panic_reaches_error_path_and_finish_is_not_lost() {
    let (mut c, trace, wakes) = controller("# panic-run", Speed::Normal);
    c.occlude(false);
    // The panic exits the worker, so use publications rather than a query reply.
    let mut error = None;
    for _ in 0..100 {
        match c.take_update(&mut Vec::new()) {
            Err(failure) => {
                error = Some(failure.to_string());
                break;
            }
            Ok(_) => {
                wakes.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    }
    assert!(error.unwrap().contains("scripted worker panic"));
    assert!(c
        .close(&mut Vec::new())
        .unwrap_err()
        .to_string()
        .contains("scripted worker panic"));
    assert_eq!(trace.lock().unwrap().finishes, 1);
}

#[test]
fn state_replies_own_bytes_and_load_restores_tick_and_picture_state() {
    let (mut c, _, wakes) = controller("at 10 halt", Speed::Normal);
    let bytes = c
        .threaded()
        .request(SessionCommand::SaveState)
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    c.occlude(false);
    wait_for(&mut c, &wakes, |s| s.halted);
    c.occlude(true);
    c.threaded()
        .request(|reply| SessionCommand::LoadState(bytes, reply))
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(sync(&mut c).ticks, Ticks(0));
    let mut cleared = false;
    for _ in 0..100 {
        if let Some(update) = c.take_update(&mut Vec::new()).unwrap() {
            if matches!(update.picture, machine_view::threaded::PictureUpdate::Clear) {
                cleared = true;
                break;
            }
        }
        wakes.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert!(cleared);
    let refusal = c
        .threaded()
        .request(|reply| SessionCommand::LoadState(vec![0], reply))
        .unwrap()
        .recv()
        .unwrap();
    assert!(refusal.is_err());
}

#[test]
fn timeline_survives_status_reads_and_load_clears_in_all_presentation_modes() {
    use machine_view::threaded::PictureUpdate;
    fn wait_for_publication(
        c: &mut Controller,
        wakes: &Receiver<()>,
        predicate: impl std::ops::Fn(&SessionSnapshot) -> bool,
    ) {
        // Command replies precede publication, so only published status can
        // guarantee that the matching timeline pictures are available.
        loop {
            let update = next_update(c, wakes, &mut Vec::new()).unwrap();
            if predicate(&update.snapshot) {
                return;
            }
        }
    }
    fn select(
        c: &Controller,
        wakes: &Receiver<()>,
        now: Duration,
    ) -> machine_view::presentation::Presentation {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(presentation) = c.take_picture_at(now) {
                return presentation;
            }
            wakes
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
        }
    }
    for (features, speed, fast_forward) in [
        ("", Speed::Normal, false),
        ("frame-stops", Speed::Normal, false),
        ("frame-stops", Speed::Unlimited, false),
        ("frame-stops", Speed::Normal, true),
    ] {
        let (mut c, _, wakes) = controller(&format!("{features}\nat 100 halt"), speed);
        let initial = c
            .threaded()
            .request(SessionCommand::SaveState)
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        c.send(SessionCommand::FastForward(fast_forward));
        c.occlude(false);
        wait_for_publication(&mut c, &wakes, |snapshot| snapshot.halted);
        assert!(!c.presentation_active());
        let between_ticks = crate::refresh::plan(
            Duration::from_millis(70),
            crate::refresh::period(Some(60_000)),
            Duration::from_millis(83),
            None,
            false,
        );
        let immediate = select(&c, &wakes, between_ticks.select_at);
        if features == "frame-stops" && speed != Speed::Unlimited && !fast_forward {
            assert_eq!(immediate.picture, PictureUpdate::Keep);
            assert!(immediate.next_due.is_some());
        } else {
            assert!(matches!(immediate.picture, PictureUpdate::Replace(_)));
        }
        assert!(matches!(
            if immediate.next_due.is_some() {
                select(&c, &wakes, Duration::MAX).picture
            } else {
                immediate.picture
            },
            PictureUpdate::Replace(_)
        ));
        let empty = select(&c, &wakes, Duration::MAX);
        assert_eq!(empty.picture, PictureUpdate::Keep);
        assert_eq!(empty.next_due, None);
        c.occlude(true);
        c.threaded()
            .request(|reply| SessionCommand::LoadState(initial, reply))
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        wait_for_publication(&mut c, &wakes, |snapshot| {
            snapshot.ticks == Ticks(0) && snapshot.occluded
        });
        let loaded = select(&c, &wakes, between_ticks.select_at);
        assert_eq!(loaded.picture, PictureUpdate::Clear);
        assert_eq!(loaded.next_due, None);
        c.close(&mut Vec::new()).unwrap();
    }
}

#[test]
fn published_counters_drive_rates_and_speed_pause_occlusion_reset_them() {
    let (mut c, _, _) = controller("", Speed::Normal);
    let mut sample = c.snapshot.clone();
    sample.occluded = false;
    for frame in 0..=60 {
        sample.elapsed = Duration::from_nanos((frame * 1_000_000_000u64).div_ceil(60));
        sample.ticks = Ticks(frame * 100);
        c.presented(Some(frame * 18 / 60));
        c.observe(&sample);
    }
    assert_eq!(c.window_title("game"), "game — 100% · 18 fps");
    sample.effective_speed = Speed::Double;
    c.observe(&sample);
    assert_eq!(c.window_title("game"), "game — set 200%");
    c.paused = true;
    sample.paused = true;
    c.observe(&sample);
    assert_eq!(c.window_title("game"), "game — paused");
    c.paused = false;
    sample.paused = false;
    sample.occluded = true;
    c.observe(&sample);
    assert_eq!(c.window_title("game"), "game — set 200%");
    sample.running = false;
    c.observe(&sample);
    assert!(c.meter.reading().is_none());
}

#[test]
fn absolute_pointer_uses_picture_coordinates_without_relative_motion() {
    let (mut c, trace, _) = controller("# absolute", Speed::Normal);
    assert!(sync(&mut c).aims);
    c.pointer(Some((123, 456)));
    c.pointer(None);
    c.motion(3.0, 2.0);
    sync(&mut c);
    let inputs = trace.lock().unwrap().inputs.clone();
    assert!(inputs.contains(&InputEvent::pointer_position(PortId(1), Some((123, 456)))));
    assert!(inputs.contains(&InputEvent::pointer_position(PortId(1), None)));
    assert!(!trace
        .lock()
        .unwrap()
        .inputs
        .contains(&InputEvent::pointer_motion(PortId(1), 3, -2)));
}

#[test]
fn media_chords_and_explicit_operations_keep_order() {
    let media = format!("media-changes\nslot 0 floppy removable test\nmedium 0 test {} 0 First\nmedium 0 test {} 0 Second\nslot 1 floppy removable test\nmedium 1 test {} 0 Other", "00".repeat(32), "11".repeat(32), "22".repeat(32));
    let (mut c, trace, _) = controller(&media, Speed::Normal);
    c.send(SessionCommand::Media(SlotId(0), MediaAction::Insert(0)));
    chord(&mut c, KeyF);
    key(&mut c, ShiftLeft, Pressed);
    chord(&mut c, KeyE);
    key(&mut c, ShiftLeft, Released);
    c.threaded()
        .request(SessionCommand::ApplyMedia)
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(
        trace.lock().unwrap().media,
        [
            (SlotId(0), MediaAction::Insert(0)),
            (SlotId(0), MediaAction::Next),
            (SlotId(1), MediaAction::Eject)
        ]
    );
    c.threaded()
        .request(|reply| SessionCommand::Reset(ResetKind::Hard, reply))
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    c.threaded()
        .request(SessionCommand::ResetHalted)
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(trace.lock().unwrap().resets, [ResetKind::Hard]);
    c.send(SessionCommand::Media(SlotId(0), MediaAction::Insert(99)));
    c.threaded()
        .request(SessionCommand::ApplyMedia)
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(
        trace.lock().unwrap().media.last(),
        Some(&(SlotId(0), MediaAction::Insert(99)))
    );
}

#[test]
fn untaken_diagnostics_survive_close_and_are_not_repeated() {
    let (mut c, _, wakes) =
        controller("at 5 warning runtime diagnostic\nat 10 halt", Speed::Normal);
    c.occlude(false);
    wait_for(&mut c, &wakes, |s| s.halted);
    let mut warnings = Vec::new();
    c.close(&mut warnings).unwrap();
    assert!(String::from_utf8_lossy(&warnings).contains("factory diagnostic"));
    assert!(String::from_utf8_lossy(&warnings).contains("runtime diagnostic"));
    let first = warnings.clone();
    c.close(&mut warnings).unwrap();
    assert_eq!(warnings, first);
}

#[test]
fn construction_errors_and_panics_return_without_a_window() {
    let failure = Controller::new(|_| Err("construction failed".into()), Speed::Normal, || {});
    assert!(failure
        .err()
        .unwrap()
        .to_string()
        .contains("construction failed"));
    let failure = Controller::new(|_| panic!("construction panicked"), Speed::Normal, || {});
    assert!(failure
        .err()
        .unwrap()
        .to_string()
        .contains("construction panicked"));
}

#[test]
fn pad_keys_and_binding_changes_are_forwarded_to_worker() {
    use unemu_core_api::PadControl;
    let (mut c, trace, _) = controller("# pad-only", Speed::Normal);
    key(&mut c, ArrowUp, Pressed);
    key(&mut c, ArrowUp, Released);
    let mut bindings = machine_view::pads::PadBindings::empty();
    bindings.bind(0, PadControl::B, Key::X);
    c.send(SessionCommand::PadBindings(bindings.clone()));
    key(&mut c, KeyX, Pressed);
    key(&mut c, KeyX, Released);
    assert_eq!(sync(&mut c).pad_bindings, bindings);
    let inputs = trace.lock().unwrap().inputs.clone();
    assert!(inputs.contains(&InputEvent::pad(PortId(2), PadControl::Up, true)));
    assert!(inputs.contains(&InputEvent::pad(PortId(2), PadControl::B, true)));
    assert!(inputs.contains(&InputEvent::pad(PortId(2), PadControl::B, false)));
}

#[test]
fn finish_failure_is_not_consumed_by_an_automatic_battery_checkpoint() {
    let (mut c, trace, wakes) = controller("battery\n# fail-finish", Speed::Unlimited);
    c.occlude(false);
    let snapshot = wait_for(&mut c, &wakes, |s| s.ticks.0 >= 60_000 || s.error.is_some());
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert!(c
        .close(&mut Vec::new())
        .unwrap_err()
        .to_string()
        .contains("finish failed"));
    assert_eq!(trace.lock().unwrap().finishes, 1);
}

#[test]
fn close_prevents_an_advance_error_between_barrier_and_finish() {
    for fail_finish in [false, true] {
        let (mut c, trace, wakes) = controller(
            if fail_finish {
                "battery\n# fail-finish"
            } else {
                ""
            },
            Speed::Unlimited,
        );
        c.occlude(false);
        let observed = trace.clone();
        let result = c.close_with_barrier(&mut Vec::new(), |session, snapshot| {
            let snapshot = snapshot.as_ref().unwrap();
            assert!(snapshot.error.is_none());
            observed.lock().unwrap().fail_after_barrier = true;
            session.send(SessionCommand::Resync).unwrap();
            let query = || {
                session
                    .request(SessionCommand::Snapshot)
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap()
            };
            let mut final_snapshot = query();
            if !snapshot.occluded {
                // Hold Finish back until the newly armed advance has failed.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while final_snapshot.error.is_none() {
                    wakes
                        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                        .unwrap();
                    final_snapshot = query();
                }
                assert!(observed.lock().unwrap().late_runs > 0);
            } else {
                assert_eq!(final_snapshot.ticks, snapshot.ticks);
                assert!(final_snapshot.error.is_none());
            }
        });
        if trace.lock().unwrap().late_runs > 0 {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("failure after close barrier"));
        } else if fail_finish {
            assert!(result.unwrap_err().to_string().contains("finish failed"));
        } else {
            result.unwrap();
        }
        assert_eq!(trace.lock().unwrap().finishes, 1);
    }
}

#[test]
fn app_focus_return_resends_stationary_pointer_and_allows_recapture() {
    for absolute in [false, true] {
        let (controller, trace, _) =
            controller(if absolute { "# absolute" } else { "" }, Speed::Normal);
        let mut app = crate::App {
            next_refresh: Duration::ZERO,
            next_picture: None,
            check_picture: true,
            frame_log: None,
            picture: None,
            captured: false,
            pointer_position: None,
            controller,
            title: String::new(),
            shown_title: String::new(),
            window: None,
            surface: None,
            failure: None,
            cursor: Some((100.0, 100.0)),
            painted: None,
        };
        let position = Some((123, 456));
        app.pointer_at(position);
        app.controller.button(MouseButton::Left, Pressed);
        app.controller.button(MouseButton::Left, Released);
        assert_eq!(sync(&mut app.controller).pointer_captured, !absolute);
        app.focus_at(false, position);
        assert!(!sync(&mut app.controller).pointer_captured);
        let before = trace.lock().unwrap().inputs.len();
        app.focus_at(true, position);
        app.controller.button(MouseButton::Left, Pressed);
        let snapshot = sync(&mut app.controller);
        assert_eq!(snapshot.pointer_captured, !absolute);
        if absolute {
            assert!(trace.lock().unwrap().inputs[before..]
                .contains(&InputEvent::pointer_position(PortId(1), position)));
        }
        app.controller.close(&mut Vec::new()).unwrap();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn command_release_follows_capture_click_without_a_publication() {
    let (mut c, trace, _) = controller("", Speed::Normal);
    let stale = c.snapshot.clone();
    c.pointer(Some((1, 1)));
    c.button(MouseButton::Left, Pressed);
    c.observe(&stale);
    assert!(!c.snapshot.pointer_captured);
    key(&mut c, SuperLeft, Pressed);
    key(&mut c, KeyG, Pressed);
    key(&mut c, KeyG, Released);
    assert!(!sync(&mut c).pointer_captured);
    assert!(!c.wants_capture());
    for state in [KeyState::Pressed, KeyState::Released] {
        assert!(!trace
            .lock()
            .unwrap()
            .inputs
            .contains(&InputEvent::key(PortId(0), Key::G, state)));
    }
    c.grab_failed().unwrap();
    assert!(!c.capture_requested);
    c.close(&mut Vec::new()).unwrap();
}

#[test]
fn quick_speed_changes_discard_samples_before_the_final_publication() {
    let (mut c, _, wakes) = controller("", Speed::Normal);
    let mut sample = c.snapshot.clone();
    sample.occluded = false;
    sample.elapsed = Duration::ZERO;
    sample.ticks = Ticks(0);
    let stale = sample.clone();
    c.observe(&sample);
    sample.elapsed = Duration::from_secs(1);
    sample.ticks = Ticks(6000);
    c.observe(&sample);
    assert!(c.meter.reading().is_some());
    c.send(SessionCommand::Speed(Speed::Unlimited));
    c.send(SessionCommand::Speed(Speed::Normal));
    assert!(c.meter.reading().is_none());
    // Wait for commands without observing their intermediate publications.
    let boundary = c
        .threaded()
        .request(SessionCommand::Snapshot)
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let final_update = loop {
        if let Some(update) = c.threaded().take_update() {
            if update.snapshot.elapsed >= boundary.elapsed {
                break update;
            }
        }
        wakes
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
    };
    assert_eq!(final_update.snapshot.effective_speed, Speed::Normal);
    c.observe(&stale);
    // Controlled counters close a full meter window without a host-time wait.
    sample = final_update.snapshot;
    sample.occluded = false;
    sample.elapsed += Duration::from_secs(2);
    sample.ticks = Ticks(100_000);
    c.observe(&sample);
    assert!(c.meter.reading().is_none());
    sample.elapsed += Duration::from_secs(1);
    sample.ticks.0 += 6000;
    c.observe(&sample);
    assert_eq!(c.meter.reading().unwrap().speed_percent, 100);
    c.close(&mut Vec::new()).unwrap();
}
