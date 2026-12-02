// SPDX-License-Identifier: AGPL-3.0-or-later
//! A bare picture window for the PC core, with host I/O confined to this application.
//! See backlog/docs/commands.md § Viewing a machine. Guest time stays in the core.

mod args;
mod controller;
mod frame_log;
mod meter;
mod refresh;
mod screen;

use args::Args;
use controller::Controller;
use machine_view::{
    threaded::{PublishedPicture, SessionCommand},
    Session,
};
use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{DeviceEvent, DeviceId, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::PhysicalKey,
    window::{CursorGrabMode, Window, WindowId},
};

#[derive(Debug)]
enum UserEvent {
    SessionUpdate,
}

struct App {
    picture: Option<PublishedPicture>,
    captured: bool,
    pointer_position: Option<(Option<(u16, u16)>, bool)>,
    controller: Controller,
    title: String,
    /// The title last given to the window, so it is set only when it changes
    /// (the rates refresh about once a second, not every frame).
    shown_title: String,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    failure: Option<String>,
    cursor: Option<(f32, f32)>,
    /// What the last paint put in the window. Timeline selections repaint only when it
    /// changed ([`screen::needs_paint`]); a redraw the platform asks for
    /// (exposure, resize) always paints.
    painted: Option<screen::Shown>,
    next_refresh: Duration,
    next_picture: Option<Duration>,
    check_picture: bool,
    frame_log: Option<frame_log::FrameLog>,
}

impl App {
    fn close(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.controller.close(&mut std::io::stderr()) {
            self.failure.get_or_insert_with(|| error.to_string());
        }
        if let Some(window) = &self.window {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
        }
        event_loop.exit();
    }

    fn fail(&mut self, error: impl std::fmt::Display, event_loop: &ActiveEventLoop) {
        eprintln!("{error}");
        self.failure = Some(error.to_string());
        self.close(event_loop);
    }

    fn pointer_position(&self) -> Option<(u16, u16)> {
        let size = self.window.as_ref().map(|window| window.inner_size());
        size.and_then(|size| {
            self.picture
                .as_ref()
                .and_then(|p| screen::geometry(p, size.width, size.height))
        })
        .and_then(|shown| self.cursor.and_then(|(x, y)| shown.pointer_position(x, y)))
    }

    fn pointer(&mut self) {
        self.pointer_at(self.pointer_position());
    }

    fn pointer_at(&mut self, position: Option<(u16, u16)>) {
        if Some((position, self.controller.paused)) != self.pointer_position {
            self.pointer_position = Some((position, self.controller.paused));
            self.controller.pointer(position);
        }
    }

    fn focus(&mut self, focused: bool) {
        self.focus_at(focused, self.pointer_position());
    }

    fn focus_at(&mut self, focused: bool, position: Option<(u16, u16)>) {
        self.controller.focus(focused);
        self.pointer_position = None;
        if focused {
            self.pointer_at(position);
        }
    }

    fn sync_capture(&mut self) -> controller::Result<()> {
        let Some(window) = &self.window else {
            return Ok(());
        };
        let capture = self.controller.wants_capture();
        if capture == self.captured {
            return Ok(());
        }
        if capture {
            if let Err(error) = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
            {
                eprintln!("cannot capture pointer: {error}");
                self.controller.grab_failed()?;
                return Ok(());
            }
        } else if let Err(error) = window.set_cursor_grab(CursorGrabMode::None) {
            eprintln!("cannot release pointer: {error}");
        }
        window.set_cursor_visible(!capture);
        self.captured = capture;
        Ok(())
    }

    fn update_title(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let title = self.controller.window_title(&self.title);
        if title != self.shown_title {
            window.set_title(&title);
            self.shown_title = title;
        }
    }

    fn paint(&mut self) -> anyhow::Result<()> {
        let Some(window) = &self.window else {
            return Ok(());
        };
        let size = window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(());
        };
        let Some(surface) = &mut self.surface else {
            return Ok(());
        };
        surface
            .resize(width, height)
            .map_err(|e| anyhow::anyhow!("resize: {e}"))?;
        let mut buffer = surface
            .buffer_mut()
            .map_err(|e| anyhow::anyhow!("pixel buffer: {e}"))?;
        let picture = self.picture.as_ref();
        screen::blit(picture, size.width, size.height, &mut buffer);
        window.pre_present_notify();
        buffer
            .present()
            .map_err(|e| anyhow::anyhow!("present: {e}"))?;
        if let Some(log) = &mut self.frame_log {
            log.present(
                picture,
                self.controller.elapsed(),
                self.controller.speed_percent(),
            )?;
        }
        self.painted = Some(screen::Shown::new(picture, size.width, size.height));
        self.controller
            .presented(picture.map(|picture| picture.serial));
        Ok(())
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            self.controller.occlude(false);
            self.focus(
                self.window
                    .as_ref()
                    .is_some_and(|window| window.has_focus()),
            );
            return;
        }
        self.shown_title = self.controller.window_title(&self.title);
        let result = (|| -> anyhow::Result<_> {
            let window = Arc::new(
                event_loop.create_window(
                    Window::default_attributes()
                        .with_title(&self.shown_title)
                        .with_inner_size(LogicalSize::new(960, 720)),
                )?,
            );
            #[cfg(target_os = "macos")]
            present_in_srgb(&window);
            let context = softbuffer::Context::new(window.clone())
                .map_err(|e| anyhow::anyhow!("display: {e}"))?;
            let surface = softbuffer::Surface::new(&context, window.clone())
                .map_err(|e| anyhow::anyhow!("surface: {e}"))?;
            Ok((window, surface))
        })();
        match result {
            Ok((window, surface)) => {
                if let Some(log) = &mut self.frame_log {
                    let period = refresh::period(
                        window
                            .current_monitor()
                            .and_then(|monitor| monitor.refresh_rate_millihertz()),
                    );
                    if let Err(error) = log.header(self.controller.snapshot.clock, period) {
                        self.fail(error, event_loop);
                        return;
                    }
                }
                if self.controller.snapshot.has_audio {
                    self.controller.send(SessionCommand::OpenAudio);
                }
                self.focus(window.has_focus());
                self.window = Some(window);
                self.surface = Some(surface);
                self.controller.occlude(false);
            }
            Err(error) => self.fail(error, event_loop),
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.focus(false);
        self.update_title();
        self.controller.occlude(true);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close(event_loop),
            WindowEvent::RedrawRequested => {
                if let Err(error) = self.paint() {
                    self.fail(error, event_loop);
                }
            }
            WindowEvent::Resized(size) => {
                self.controller.occlude(size.width == 0 || size.height == 0);
                self.pointer();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Occluded(occluded) => self.controller.occlude(occluded),
            WindowEvent::Focused(focused) => {
                self.focus(focused);
                self.update_title();
            }
            #[cfg(target_os = "macos")]
            WindowEvent::ModifiersChanged(modifiers) => {
                self.controller.modifiers_changed(modifiers.state());
                self.update_title();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(key) = event.physical_key {
                    match self
                        .controller
                        .key(key, event.state, &mut std::io::stderr())
                    {
                        Ok(true) => self.close(event_loop),
                        Ok(false) => {}
                        Err(error) => self.fail(error, event_loop),
                    }
                    self.update_title();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some((position.x as f32, position.y as f32));
                self.pointer();
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.pointer();
            }
            WindowEvent::MouseInput { button, state, .. } => self.controller.button(button, state),
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            self.controller.motion(dx, dy);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: UserEvent) {
        if event_loop.exiting() {
            return;
        }
        let update = match self.controller.take_update(&mut std::io::stderr()) {
            Ok(update) => update,
            Err(error) => {
                self.fail(error, event_loop);
                return;
            }
        };
        if update.is_some() {
            // Status is independent of the timeline: the legacy picture can
            // already be newer than the one the display is due to show.
            if let Err(error) = self.sync_capture() {
                self.fail(error, event_loop);
                return;
            }
            self.pointer();
        }
        self.check_picture = true;
        self.update_title();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        // A proxy wake can race a publication lock. Retry status before
        // sleeping; picture selection below has its own refresh retry.
        match self.controller.take_update(&mut std::io::stderr()) {
            Ok(Some(_)) => self.check_picture = true,
            Ok(None) => {}
            Err(error) => {
                self.fail(error, event_loop);
                return;
            }
        }
        let period = refresh::period(self.window.as_ref().and_then(|window| {
            window
                .current_monitor()
                .and_then(|monitor| monitor.refresh_rate_millihertz())
        }));
        let now = self.controller.elapsed();
        let active = self.window.is_some() && self.controller.presentation_active();
        let plan = refresh::plan(now, period, self.next_refresh, self.next_picture, active);
        self.next_refresh = plan.next_refresh;
        if self.check_picture || plan.select {
            self.check_picture = false;
            if let Some(presentation) = self.controller.take_picture_at(plan.select_at) {
                if let Some(log) = &mut self.frame_log {
                    if let Err(error) = log.take(
                        &presentation,
                        self.controller.elapsed(),
                        self.controller.speed_percent(),
                    ) {
                        self.fail(error, event_loop);
                        return;
                    }
                }
                self.next_picture = presentation.next_due;
                let size = self
                    .window
                    .as_ref()
                    .map(|window| window.inner_size())
                    .unwrap_or_default();
                let redraw = screen::apply_presentation(
                    &mut self.picture,
                    &mut self.painted,
                    presentation.picture,
                    size.width,
                    size.height,
                );
                self.pointer();
                if redraw {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            } else {
                self.next_picture = Some(self.next_refresh);
            }
        }
        if let Err(error) = self.sync_capture() {
            self.fail(error, event_loop);
            return;
        }
        self.update_title();
        let plan = refresh::plan(now, period, self.next_refresh, self.next_picture, active);
        let mut wake = plan.wake;
        if let Some(log) = &mut self.frame_log {
            if let Err(error) = log.flush_due(self.controller.elapsed()) {
                self.fail(error, event_loop);
                return;
            }
            wake = Some(wake.map_or(log.next_flush(), |wake| wake.min(log.next_flush())));
        }
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, |wake| {
            ControlFlow::WaitUntil(Instant::now() + wake.saturating_sub(self.controller.elapsed()))
        }));
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Err(error) = self.controller.close(&mut std::io::stderr()) {
            eprintln!("finish: {error}");
            self.failure.get_or_insert_with(|| error.to_string());
        }
    }
}

/// Gives the window the sRGB colour space.
///
/// The pixel buffer reaches CoreGraphics tagged as device RGB, which current
/// macOS treats as sRGB. In a window that follows the display's colour space
/// (a wide-gamut one on most built-in panels), CoreGraphics colour-matches
/// every presented image to it on the CPU, several milliseconds a paint at
/// Retina sizes. In an sRGB window that step is a plain copy, and the window
/// server matches the window to the display instead.
#[cfg(target_os = "macos")]
fn present_in_srgb(window: &Window) {
    use objc2_app_kit::{NSColorSpace, NSView};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: an AppKit handle points to the window's live NSView, and window
    // creation runs on the main thread that owns it.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    if let Some(window) = view.window() {
        window.setColorSpace(Some(&NSColorSpace::sRGBColorSpace()));
    }
}

fn build_session(
    args: &Args,
    warnings: &mut impl std::io::Write,
) -> anyhow::Result<(String, Session)> {
    use assembly::{DeviceId, ObservationPolicy, ObservationRequest, OutputKind};
    use unemu_core_api::Machine;
    let (name, mut loaded) = unemupc::run::load_named_machine(
        &args.machine,
        assembly::AssemblyOptions {
            allow_unlisted_firmware: args.allow_unlisted_firmware,
        },
        &args.rom_dirs,
        warnings,
    )?;
    unemupc::run::select_cpu_engine(&mut loaded, args.cpu_engine).map_err(anyhow::Error::msg)?;
    unemupc::run::enable_jitdump(&loaded, args.jitdump.as_deref(), warnings)?;
    let display = loaded
        .cards
        .iter()
        .find(|(_, device)| matches!(device, DeviceId::Mda | DeviceId::Vga))
        .map(|(_, device)| *device)
        .ok_or_else(|| anyhow::anyhow!("machine has no display"))?;
    let title = name.unwrap_or_else(|| {
        args.machine
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let assembled = loaded.assemble(&ObservationPolicy {
        routes: vec![ObservationRequest {
            device: display,
            output: OutputKind::TextScanout,
            byte_limit: 0,
        }],
        ..ObservationPolicy::default()
    })?;
    writeln!(
        warnings,
        "{}",
        unemupc::run::cpu_banner(&loaded.config, &assembled)
    )?;
    let machine = unemu_pc_core::PcMachine::from_assembled(&loaded.config, assembled)?;
    let display = machine
        .description()
        .displays
        .first()
        .ok_or_else(|| anyhow::anyhow!("machine has no display"))?
        .id;
    let mut session = Session::new(Box::new(machine) as Box<dyn Machine>, display, warnings)
        .map_err(|error| anyhow::anyhow!("start session: {error}"))?;
    session.select_speed(args.speed, Duration::ZERO);
    session.occlusion_changed(true, Duration::ZERO);
    Ok((title, session))
}

fn run(args: Args) -> anyhow::Result<()> {
    let frame_log = args
        .frame_log
        .as_deref()
        .map(frame_log::FrameLog::create)
        .transpose()?;
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let (title_sender, title_receiver) = std::sync::mpsc::channel();
    let speed = args.speed;
    let controller = Controller::new(
        move |warnings| {
            // Construction diagnostics must precede window creation, including
            // failed startup, whose spawn error has no diagnostic receiver.
            use std::io::Write;
            let mut diagnostic = std::io::stderr();
            diagnostic.write_all(warnings)?;
            warnings.clear();
            match build_session(&args, &mut diagnostic) {
                Ok((title, session)) => {
                    let _ = title_sender.send(title);
                    Ok(session)
                }
                Err(error) => Err(format!("{error:#}").into()),
            }
        },
        speed,
        move || {
            let _ = proxy.send_event(UserEvent::SessionUpdate);
        },
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    let title = title_receiver.recv()?;
    let mut app = App {
        picture: None,
        captured: false,
        pointer_position: None,
        controller,
        title,
        shown_title: String::new(),
        window: None,
        surface: None,
        failure: None,
        cursor: None,
        painted: None,
        next_refresh: Duration::ZERO,
        next_picture: None,
        check_picture: true,
        frame_log,
    };
    let result = event_loop.run_app(&mut app);
    let finished = app.controller.close(&mut std::io::stderr());
    let logged = app
        .frame_log
        .as_mut()
        .map_or(Ok(()), frame_log::FrameLog::flush);
    if result.is_err() {
        if let Err(error) = &finished {
            eprintln!("finish: {error}");
        }
    }
    logged?;
    result?;
    finished.map_err(|e| anyhow::anyhow!("finish: {e}"))?;
    if let Some(error) = app.failure {
        anyhow::bail!(error);
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let words: Vec<_> = std::env::args_os().skip(1).collect();
    if matches!(words.as_slice(), [word] if word == "--version" || word == "--about") {
        print!(
            "unemupc-view {}\n{}",
            env!("CARGO_PKG_VERSION"),
            unemupc::notice()
        );
        return std::process::ExitCode::SUCCESS;
    }
    if words.is_empty() || matches!(words.as_slice(), [word] if word == "--help" || word == "-h") {
        print!("{}", args::USAGE);
        return std::process::ExitCode::SUCCESS;
    }
    let args = match Args::parse(&words) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{}{error}", args::USAGE);
            return 2.into();
        }
    };
    let result = run(args);
    let _ = unemupc::jitdump::report_lost(&mut std::io::stderr());
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            1.into()
        }
    }
}
