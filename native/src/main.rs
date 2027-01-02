mod art_mode;
mod art_picker;
mod at_a_glance;
mod backend;
mod cover;
mod dashboard;
mod touch_settings;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use backend::{Command, Playback, Snapshot, Update, View};
use serde_json::json;
use slint::{ComponentHandle, Image, Timer, TimerMode};

slint::include_modules!();

struct DisplayState {
    art: std::rc::Rc<std::cell::RefCell<art_picker::Controller>>,
    artwork: Option<String>,
    timing: Option<PlaybackTiming>,
    original_cover: Option<image::RgbaImage>,
    cover_style: Option<(u32, bool, i32, i32)>,
    preview_style: Option<(bool, i32, i32)>,
}

struct PlaybackTiming {
    position: f64,
    runtime: f64,
    advance_for: f64,
    sampled_at: Instant,
}

impl DisplayState {
    fn new(window: &NowPlaying, jobs: tokio::sync::watch::Sender<Option<backend::ArtJob>>) -> Self {
        Self {
            art: art_picker::Controller::install(window, jobs),
            artwork: None,
            timing: None,
            original_cover: None,
            cover_style: None,
            preview_style: None,
        }
    }

    fn apply(&mut self, window: &NowPlaying, update: Update, now: Duration) {
        match update {
            Update::Snapshot(snapshot, sampled_at) => {
                self.snapshot(window, &snapshot, sampled_at);
                self.art.borrow_mut().sync(window, &snapshot, now);
            }
            Update::Art(serial, result) => {
                self.art.borrow_mut().receive(window, serial, result, now)
            }
            Update::Offline => {
                self.art.borrow_mut().offline(window);
                self.snapshot(window, &Snapshot::default(), Instant::now());
                window.set_busy(false);
                window.global::<Dashboard>().set_sending(false);
            }
            Update::Artwork(path, image) if self.artwork.as_deref() == Some(path.as_str()) => {
                self.original_cover = Some(image);
                self.cover_style = None;
                self.preview_style = None;
                window.set_has_cover(true);
                self.refresh_artwork(window);
            }
            Update::Artwork(..) => {}
            Update::CommandFinished(command, result) => {
                dashboard::command_finished(window, command, result)
            }
        }
    }

    fn snapshot(&mut self, window: &NowPlaying, snapshot: &Snapshot, sampled_at: Instant) {
        dashboard::sync(window, snapshot);
        let device = snapshot.selected();
        let playback = snapshot.playback();
        let device_id = device.map(|value| value.id.as_str()).unwrap_or_default();
        if window.get_device_id() != device_id {
            window.set_error("".into());
        }
        window.set_device_id(device_id.into());
        window.set_device(
            device
                .map(|value| value.name.as_str())
                .unwrap_or_default()
                .into(),
        );
        window.set_can_control(
            playback.is_some() && device.is_some_and(|value| value.can_control_playback),
        );
        window.set_paused(device.is_some_and(|value| value.state == "paused"));
        window.set_playback_state(device.map_or("", |device| device.state.as_str()).into());
        window.set_live(playback.is_some_and(|play| play.live));

        let artwork = playback.and_then(Playback::artwork_path);
        if artwork != self.artwork.as_deref() {
            self.artwork = artwork.map(str::to_owned);
            window.set_has_cover(false);
            window.set_cover(Image::default());
            self.original_cover = None;
            self.cover_style = None;
            self.preview_style = None;
            window
                .global::<Dashboard>()
                .set_preview_art(Image::default());
        }

        if let Some(play) = playback {
            window.set_message("".into());
            window.set_track_title(play.title.as_str().into());
            window.set_artist(
                play.artist
                    .as_deref()
                    .or(play.subtitle.as_deref())
                    .unwrap_or_default()
                    .into(),
            );
            window.set_album(play.album.as_deref().unwrap_or_default().into());
            window.set_details(track_details(play).into());
            window.set_format(stream_format(play).into());
            self.timing = play
                .position
                .zip(play.runtime)
                .and_then(|(position, runtime)| {
                    (runtime > 0.0).then_some(PlaybackTiming {
                        position,
                        runtime,
                        advance_for: play.advance_for,
                        sampled_at,
                    })
                });
        } else {
            let (title, detail, action) = message(snapshot);
            window.set_message(if title.is_empty() {
                window.get_clock()
            } else {
                title.into()
            });
            window.set_message_detail(detail.into());
            window.set_message_action(action.into());
            window.set_format("".into());
            self.timing = None;
        }
        self.refresh_progress(window);
    }

    fn refresh_artwork(&mut self, window: &NowPlaying) {
        let Some(art) = self.original_cover.as_ref() else {
            return;
        };
        let dashboard = window.global::<Dashboard>();
        let size = window.get_artwork_size().round().clamp(32.0, 640.0) as u32;
        let contain = dashboard.get_contain_cover();
        let radius = dashboard.get_cover_radius();
        let edge = dashboard.get_cover_edge();
        if dashboard.get_panel() == "cover" {
            let draft = (
                dashboard.get_draft_contain(),
                dashboard.get_draft_radius(),
                dashboard.get_draft_edge(),
            );
            if self.preview_style != Some(draft) {
                dashboard.set_preview_art(cover::styled(
                    art,
                    130,
                    draft.0,
                    draft.1 as f32,
                    draft.2 as f32,
                ));
                self.preview_style = Some(draft);
            }
        }
        let style = (size, contain, radius, edge);
        if self.cover_style != Some(style) {
            window.set_cover(cover::styled(
                art,
                size,
                contain,
                radius as f32,
                edge as f32,
            ));
            self.cover_style = Some(style);
        }
    }

    fn refresh_progress(&self, window: &NowPlaying) {
        if let Some(timing) = &self.timing {
            let sampled = timing
                .sampled_at
                .elapsed()
                .as_secs_f64()
                .min(timing.advance_for);
            let position = (timing.position + sampled).min(timing.runtime);
            window.set_progress((position / timing.runtime) as f32);
            window.set_elapsed(timestamp(position).into());
            window.set_remaining(format!("−{}", timestamp(timing.runtime - position)).into());
        } else {
            window.set_elapsed("".into());
        }
    }
}

fn message(snapshot: &Snapshot) -> (&'static str, &'static str, &'static str) {
    if snapshot.updates_paused {
        return (
            "Jellyfin updates paused",
            "Resume updates in Settings to see playback again.",
            "updates",
        );
    }
    match snapshot.status.as_str() {
        "" => ("Connecting to PeekBead…", "", ""),
        "connecting" => ("Connecting to Jellyfin…", "", ""),
        "unconfigured" => (
            "Connect to Jellyfin",
            "Approve a Quick Connect code from your Jellyfin account.",
            "connection",
        ),
        "unauthenticated" => (
            "Sign in again",
            "Jellyfin rejected this display’s sign-in.",
            "connection",
        ),
        "forbidden" => (
            "Access denied",
            "Check this display account’s permissions on Jellyfin.",
            "connection",
        ),
        "unavailable" => (
            "Jellyfin unavailable",
            "The display will reconnect when the server is reachable.",
            "",
        ),
        "ready" => match snapshot.selected().map(|device| device.state.as_str()) {
            Some("offline") => (
                "Device not reporting",
                "Playback will appear when Jellyfin reports this device again.",
                "devices",
            ),
            Some("ambiguous") => (
                "Multiple playback sessions",
                "Jellyfin reported more than one playback session for this device.",
                "devices",
            ),
            Some("idle") => ("", "Waiting for playback", ""),
            Some(_) => ("Waiting for playback", "", ""),
            None => (
                "Choose a playback device",
                "Select the screen or speaker you want to follow.",
                "devices",
            ),
        },
        _ => ("Waiting for Jellyfin…", "", ""),
    }
}

fn timestamp(seconds: f64) -> String {
    let seconds = seconds as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn track_details(play: &Playback) -> String {
    let year = play.album_year.map(|value| value.to_string());
    let runtime = play.runtime.map(|seconds| {
        let minutes = (seconds / 60.0).round() as u64;
        if minutes >= 60 {
            format!("{}h {}m", minutes / 60, minutes % 60)
        } else {
            format!("{} min", minutes.max(1))
        }
    });
    [year, runtime]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

fn stream_format(play: &Playback) -> String {
    let sample_rate = play
        .sample_rate
        .map(|value| (f64::from(value) / 1000.0).to_string());
    let resolution = match (play.bit_depth, sample_rate) {
        (Some(depth), Some(rate)) => Some(format!("{depth}/{rate}")),
        (Some(depth), None) => Some(format!("{depth}-bit")),
        (None, Some(rate)) => Some(format!("{rate} kHz")),
        (None, None) => None,
    };
    let codec = play.audio_codec.as_ref().map(|value| value.to_uppercase());
    if codec.is_none() && resolution.is_none() {
        return play.diagnostics.clone().unwrap_or_default();
    }
    [codec, resolution]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

struct Options {
    port: u16,
    fullscreen: bool,
    demo: bool,
    connect: bool,
}

fn options() -> Result<Options, &'static str> {
    let mut args = std::env::args().skip(1);
    let mut options = Options {
        port: 8765,
        fullscreen: false,
        demo: false,
        connect: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                options.port = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .filter(|value| *value != 0)
                    .ok_or("--port needs a value from 1 to 65535")?
            }
            "--fullscreen" => options.fullscreen = true,
            "--demo" => options.demo = true,
            "--connect" => options.connect = true,
            "-h" | "--help" => {
                println!("Usage: peekbead-slint [--port PORT] [--fullscreen] [--demo | --connect]");
                std::process::exit(0);
            }
            _ => return Err("Run --help for usage."),
        }
    }
    if options.demo && options.connect {
        return Err("Use --demo to start a demo or --connect to use an existing server.");
    }
    Ok(options)
}

fn current_view(window: &NowPlaying) -> View {
    let visible = window.get_visible_view();
    View {
        screen: visible.then(|| dashboard::screen_name(&window.global::<Dashboard>().get_screen())),
        art_visible: visible && window.global::<Art>().get_active(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = options()?;
    let listener = if options.connect {
        None
    } else {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, options.port))
            .map_err(|error| format!("Could not start PeekBead on port {}: {error}. Use --connect to open a running service.", options.port))?;
        listener.set_nonblocking(true)?;
        Some(listener)
    };

    let window = NowPlaying::new()?;
    let directory = peekbead::settings_directory();
    let persist_screen = !options.demo;
    let mut current_screen = if persist_screen {
        dashboard::saved_screen(&directory)
    } else {
        "jellyfin"
    };
    window
        .global::<Dashboard>()
        .set_screen(current_screen.into());
    window.window().set_fullscreen(options.fullscreen);
    let (art, jobs) = tokio::sync::watch::channel(None);
    let (send_update, updates) = mpsc::channel();
    let (commands, receive_command) = tokio::sync::mpsc::channel(2);
    let (view, receive_view) = tokio::sync::watch::channel(current_view(&window));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let service = move |closed: tokio::sync::oneshot::Receiver<()>| {
        runtime.block_on(async move {
            let session = async move {
                tokio::select! {
                    _ = closed => {},
                    result = backend::run(options.port, send_update, receive_command, receive_view, jobs) => {
                        if let Err(error) = result {
                            eprintln!("PeekBead connection stopped: {error}");
                        }
                    }
                }
            };
            if let Some(listener) = listener {
                let listener = tokio::net::TcpListener::from_std(listener)
                    .map_err(|error| error.to_string())?;
                peekbead::serve_until(
                    listener,
                    peekbead::settings_directory(),
                    options.demo,
                    session,
                )
                .await
                .map_err(|error| error.to_string())?;
            } else {
                session.await;
            }
            Ok(())
        })
    };

    let weak = window.as_weak();
    let sender = commands.clone();
    window.on_control(move |action| {
        let Some(window) = weak.upgrade() else { return };
        if window.global::<Art>().get_active()
            || window.global::<GlanceView>().get_active()
            || window.get_busy()
            || !window.get_can_control()
        {
            return;
        }
        if !matches!(action.as_str(), "PreviousTrack" | "PlayPause" | "NextTrack") {
            return;
        }
        let command = Command {
            endpoint: "playback",
            payload: json!({"id": window.get_device_id().as_str(), "command": action.as_str()}),
        };
        if sender.try_send(command).is_ok() {
            window.set_busy(true);
            window.set_error("".into());
        }
    });

    let weak = window.as_weak();
    let sender = commands.clone();
    window
        .global::<Dashboard>()
        .on_send(move |action, a, b, c| {
            let Some(window) = weak.upgrade() else { return };
            let dashboard = window.global::<Dashboard>();
            if let Some(command) = dashboard::command(&action, &a, &b, &c)
                && !dashboard.get_sending()
                && sender.try_send(command).is_ok()
            {
                dashboard.set_sending(true);
                dashboard.set_notice(
                    if action == "search" {
                        "Looking for cities…"
                    } else {
                        ""
                    }
                    .into(),
                );
            }
        });

    let weak = window.as_weak();
    let sender = commands.clone();
    window
        .global::<Dashboard>()
        .on_save_glance(move |clock, unit, city| {
            let Some(window) = weak.upgrade() else { return };
            let dashboard = window.global::<Dashboard>();
            if !dashboard.get_sending()
                && sender
                    .try_send(dashboard::glance(&clock, &unit, city))
                    .is_ok()
            {
                dashboard.set_sending(true);
            }
        });

    let weak = window.as_weak();
    let commands_for_glance = commands.clone();
    window.global::<GlanceView>().on_save(move |options| {
        let Some(window) = weak.upgrade() else { return };
        let dashboard = window.global::<Dashboard>();
        if !dashboard.get_sending()
            && commands_for_glance
                .try_send(at_a_glance::command(options))
                .is_ok()
        {
            dashboard.set_sending(true);
        }
    });
    let weak = window.as_weak();
    let mut state = DisplayState::new(&window, art);
    let clock = Instant::now();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
        let Some(window) = weak.upgrade() else { return };
        let visible = window.window().is_visible() && !window.window().is_minimized();
        let next_screen = dashboard::screen_name(&window.global::<Dashboard>().get_screen());
        if current_screen != next_screen {
            current_screen = next_screen;
            if persist_screen && let Err(error) = dashboard::save_screen(&directory, current_screen)
            {
                eprintln!("Could not save the selected screen: {error}");
            }
        }
        window.set_visible_view(visible);
        let now = clock.elapsed();
        for update in updates.try_iter() {
            state.apply(&window, update, now);
        }
        state.art.borrow_mut().tick(&window, now);
        let next = current_view(&window);
        view.send_if_modified(|old| std::mem::replace(old, next) != next);
        touch_settings::flush(&window, &commands);
        if visible {
            dashboard::clock(&window);
            if window.get_playback_state() == "idle"
                && window.get_message_detail() == "Waiting for playback"
            {
                window.set_message(window.get_clock());
            }
            state.refresh_progress(&window);
            state.refresh_artwork(&window);
        }
    });

    run_window(&window, service)
}

fn run_window(
    window: &NowPlaying,
    service: impl FnOnce(tokio::sync::oneshot::Receiver<()>) -> Result<(), String> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    let (close, closed) = tokio::sync::oneshot::channel();
    let service = std::thread::spawn(move || service(closed));
    let result = window.run();
    let _ = close.send(());
    service
        .join()
        .map_err(|_| "PeekBead service thread panicked.")??;
    Ok(result?)
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use i_slint_backend_testing::mock_elapsed_time;
    use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
    use slint::{
        LogicalPosition, PhysicalSize,
        platform::{PointerEventButton, WindowEvent},
    };

    pub(crate) fn tap(app: &NowPlaying, position: LogicalPosition) {
        let button = PointerEventButton::Left;
        app.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        app.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        mock_elapsed_time(Duration::from_millis(50));
    }

    pub(crate) fn press(app: &NowPlaying, label: &str) {
        let element = button(app, label);
        let pos = element.absolute_position();
        let size = element.size();
        assert!(
            pos.y >= 0. && pos.x >= 0. && pos.y + size.height <= 480. && pos.x + size.width <= 800.,
            "{label}: {pos:?} {size:?}"
        );
        tap(
            app,
            LogicalPosition::new(pos.x + size.width / 2., pos.y + size.height / 2.),
        );
    }

    pub(crate) fn key(app: &NowPlaying, text: impl Into<slint::SharedString>) {
        let text = text.into();
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }

    pub(crate) fn button(app: &NowPlaying, label: &str) -> ElementHandle {
        ElementHandle::find_by_accessible_label(app, label)
            .find(|element| {
                element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
            })
            .unwrap_or_else(|| panic!("missing {label:?}"))
    }

    pub(crate) fn touchscreen() -> NowPlaying {
        slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            mock_time: true,
            renderer_name: Some("software".into()),
            ..Default::default()
        })))
        .unwrap();
        let app = NowPlaying::new().unwrap();
        app.window().set_size(PhysicalSize::new(800, 480));
        app
    }

    pub(crate) fn capture(app: &NowPlaying, name: &str) {
        let pixels = app.window().take_snapshot().unwrap();
        assert_eq!((pixels.width(), pixels.height()), (800, 480));
        if let Some(directory) = std::env::var_os("PEEKBEAD_UI_TEST_IMAGES") {
            image::save_buffer(
                std::path::Path::new(&directory).join(name),
                pixels.as_bytes(),
                pixels.width(),
                pixels.height(),
                image::ColorType::Rgba8,
            )
            .unwrap();
        }
    }

    #[test]
    fn closing_an_active_frame_waits_for_the_service_shutdown_result() {
        slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            threading: true,
            ..Default::default()
        })))
        .unwrap();
        let window = NowPlaying::new().unwrap();
        window.global::<Art>().set_active(true);
        window.set_visible_view(true);
        assert!(current_view(&window).art_visible);
        slint::quit_event_loop().unwrap();
        let result = run_window(&window, |closed| {
            closed.blocking_recv().unwrap();
            Err("Panel restoration failed".into())
        });
        assert_eq!(result.unwrap_err().to_string(), "Panel restoration failed");
    }

    #[test]
    fn touchscreen_layout_and_device_settings_at_800_by_480() {
        let app = touchscreen();
        let (art, _jobs) = tokio::sync::watch::channel(None);
        let mut displayed = DisplayState::new(&app, art);
        let snapshot = serde_json::from_value(json!({
            "status": "ready", "selected": "demo-player", "theme": "tokyo", "coverStyle": {"radius": 18},
            "devices": [{
                "id": "demo-player", "name": "Desk", "state": "playing", "canControlPlayback": true,
                "playback": {"title": "A Quiet Orbit", "artist": "Night Lines", "album": "After Dark",
                    "albumYear": 2024, "runtime": 480, "position": 67, "audioCodec": "flac", "bitDepth": 24,
                    "sampleRate": 96000, "artworkUrl": "/static/demo-cover.webp"}
            }]
        })).unwrap();
        displayed.apply(
            &app,
            Update::Snapshot(Box::new(snapshot), Instant::now()),
            Duration::ZERO,
        );
        displayed.apply(
            &app,
            Update::Artwork(
                "/static/demo-cover.webp".into(),
                image::load_from_memory(include_bytes!("../../web/demo-cover.webp"))
                    .unwrap()
                    .into_rgba8(),
            ),
            Duration::ZERO,
        );
        dashboard::clock(&app);
        app.show().unwrap();

        assert_eq!(app.get_format(), "FLAC 24/96");
        assert!(app.get_artwork_size() >= 280.0);
        assert!(
            button(&app, "Enter fullscreen")
                .accessible_label()
                .is_some()
        );

        capture(&app, "playback.png");

        button(&app, "Display menu").invoke_accessible_default_action();
        button(&app, "Settings").invoke_accessible_default_action();
        assert_eq!(app.global::<Dashboard>().get_panel(), "settings");
        button(&app, "Album cover").invoke_accessible_default_action();
        assert_eq!(app.global::<Dashboard>().get_panel(), "cover");
        displayed.refresh_artwork(&app);
        capture(&app, "cover-settings.png");
        button(&app, "Back").invoke_accessible_default_action();
        button(&app, "Jellyfin").invoke_accessible_default_action();
        button(&app, "Connection").invoke_accessible_default_action();
        assert_eq!(app.global::<Dashboard>().get_panel(), "connection");
        assert!(
            button(&app, "Start Quick Connect")
                .accessible_label()
                .is_some()
        );
        button(&app, "Close").invoke_accessible_default_action();
        assert!(app.global::<Dashboard>().get_panel().is_empty());
        button(&app, "Display menu").invoke_accessible_default_action();
        button(&app, "Modules").invoke_accessible_default_action();
        button(&app, "Services").invoke_accessible_default_action();
        assert_eq!(app.global::<Dashboard>().get_screen(), "services");
        assert!(button(&app, "Manage services").accessible_label().is_some());
    }
}
