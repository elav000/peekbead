use serde::{Deserialize, Deserializer};
use serde_json::json;
use slint::{Color, ComponentHandle, SharedString};

use crate::{
    GlanceOptions, GlanceView, NowPlaying, Readings,
    backend::{Command, Glance},
};

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub source: String,
    pub slideshow: bool,
    pub second_hand: bool,
    pub library_id: String,
    pub generation: String,
    pub folder: String,
}

impl Settings {
    pub fn options(&self) -> GlanceOptions {
        GlanceOptions {
            source: self.source.as_str().into(),
            slideshow: self.slideshow,
            second_hand: self.second_hand,
            library_id: self.library_id.as_str().into(),
            generation: self.generation.as_str().into(),
        }
    }
}

pub fn command(options: GlanceOptions) -> Command {
    Command {
        endpoint: "at-a-glance",
        payload: json!({
            "generation": options.generation.as_str(),
            "slideshow": options.slideshow,
            "source": options.source.as_str(),
            "libraryId": options.library_id.as_str(),
            "secondHand": options.second_hand,
        }),
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Details {
    temperature: Option<f64>,
    code: Option<u8>,
    high: Option<i32>,
    low: Option<i32>,
    feels_like: Option<i32>,
    wind: Option<i32>,
    precip: Option<i32>,
    precip_hours: Option<i32>,
    aqi: Option<i32>,
    stale: bool,
    aqi_stale: bool,
}

// Only an absent key means a legacy snapshot. Explicit null means no readings.
pub fn details<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Details>, D::Error> {
    Ok(Some(Option::<Details>::deserialize(d)?.unwrap_or_default()))
}

fn condition(code: Option<u8>) -> &'static str {
    match code {
        Some(0) => "Clear",
        Some(1) => "Mostly clear",
        Some(2) => "Partly cloudy",
        Some(3) => "Overcast",
        Some(45 | 48) => "Fog",
        Some(71 | 73 | 75 | 77 | 85 | 86) => "Snow",
        Some(51..=82) => "Rain",
        Some(95..) => "Thunderstorms",
        _ => "—",
    }
}

fn air(value: Option<i32>) -> (SharedString, Color) {
    let Some(value) = value else {
        return ("—".into(), Color::from_rgb_u8(180, 190, 200));
    };
    let (label, rgb) = match value {
        ..=50 => ("Good", 0x90dcb1),
        51..=100 => ("Moderate", 0xffdf78),
        101..=150 => ("Unhealthy for sensitive groups", 0xffb277),
        151..=200 => ("Unhealthy", 0xff8585),
        201..=300 => ("Very unhealthy", 0xd9a2ff),
        _ => ("Hazardous", 0xff90b4),
    };
    (
        format!("{value} · {label}").into(),
        Color::from_argb_encoded(0xff000000 | rgb),
    )
}

fn degrees(value: Option<i32>) -> SharedString {
    value.map_or_else(|| "—".into(), |n| format!("{n}°").into())
}

fn readings(glance: &Glance) -> Readings {
    let Some(city) = &glance.location else {
        return Readings::default();
    };
    let legacy = glance
        .observation
        .as_ref()
        .map(|obs| Details {
            temperature: Some(obs.temperature.into()),
            code: Some(obs.code),
            stale: glance.status == "stale",
            ..Default::default()
        })
        .unwrap_or_default();
    let data = glance.details.as_ref().unwrap_or(&legacy);
    let (aqi, air_color) = air(data.aqi);
    let units = if glance.unit == "F" { "mph" } else { "km/h" };
    Readings {
        place: city.label.as_str().into(),
        temperature: degrees(data.temperature.map(|n| n as i32)),
        high: degrees(data.high),
        low: degrees(data.low),
        feels_like: degrees(data.feels_like),
        condition: condition(data.code).into(),
        stale: data.stale,
        aqi_stale: data.aqi_stale,
        aqi,
        air_color,
        wind: data
            .wind
            .map_or_else(|| "—".into(), |v| format!("{v} {units}").into()),
        precip: match (data.precip, data.precip_hours) {
            (None, _) => "—".into(),
            (Some(0), _) => "0%".into(),
            (Some(n), Some(h)) => format!("{n}% in {h}h").into(),
            (Some(n), None) => format!("{n}%").into(),
        },
    }
}

pub fn weather(window: &NowPlaying, glance: &Glance) {
    window.global::<GlanceView>().set_weather(readings(glance));
}

// The Slint software renderer does not implement arbitrary element rotation.
// Rasterize just the dial, independently of the weather and slide layers.
pub fn dial(seconds: i32, second_hand: bool) -> slint::Image {
    use std::fmt::Write;
    let mut svg = String::from(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="-120 -120 240 240" stroke-linecap="round" stroke="white" stroke-width="7">"##,
    );
    for tick in 0..12 {
        write!(
            svg,
            r##"<path stroke="#d6d9db" transform="rotate({})" d="M0 -111V-89"/>"##,
            tick * 30
        )
        .unwrap();
    }
    write!(svg,
        r#"<path stroke-width="8" transform="rotate({})" d="M0 7V-54"/><path transform="rotate({})" d="M0 7V-94"/>"#,
        seconds as f32 / 120., seconds as f32 / 10.
    ).unwrap();
    if second_hand {
        write!(
            svg,
            r##"<path stroke="#ff914e" stroke-width="2" transform="rotate({})" d="M0 19V-106"/>"##,
            seconds * 6
        )
        .unwrap();
    }
    svg.push_str(r##"<circle r="5" stroke="none" fill="#ff914e"/></svg>"##);
    slint::Image::load_from_svg_data(svg.as_bytes()).expect("valid dial SVG")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Art, Dashboard,
        art_picker::Controller,
        backend::{ArtError, ArtJob, ArtReply, ArtRequest, Snapshot},
        cover, dashboard,
        ui_tests::{capture, key, press, tap, touchscreen},
    };
    use i_slint_backend_testing::mock_elapsed_time;
    use slint::{LogicalPosition, Model, platform::Key};
    use std::{
        cell::RefCell,
        rc::Rc,
        time::{Duration, Instant},
    };
    use tokio::sync::watch;

    fn glance_snapshot(source: &str) -> Snapshot {
        serde_json::from_value(json!({
            "status":"ready", "selected":"desk",
            "devices":[{"id":"desk", "state":"paused", "canControlPlayback":true,"playback":{"title":"Moon"}}],
            "artMode":{"available":false,"generation":"covers","idleMode":"glance","automatic":false,"intervalSeconds":5,"maxAgeDays":73},
            "atAGlance":{"slideshow":true,"source":source,"generation":"photos","folder":"/example/Pictures/PeekBead","libraryId":"album"},
            "glance":{"unit":"C","location":{"label":"A very long city label ".repeat(7)},"observation":null,
                "details":{"temperature":-112.0,"code":95,"high":108,"low":-113,"feelsLike":-120,
                    "wind":123,"precip":100,"precipHours":4,"aqi":150,"stale":true,"aqiStale":true}}
        })).unwrap()
    }

    #[test]
    fn glance_automatic_enters_without_cover_access_and_cancels_on_play() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        let sec = Duration::from_secs;
        let mut data = glance_snapshot("local");
        let tick = |t| controller.borrow_mut().tick(&app, sec(t));
        let sync = |data: &Snapshot, t| controller.borrow_mut().sync(&app, data, sec(t));
        app.show().unwrap();
        sync(&data, 0);
        tick(299);
        assert!(jobs.borrow().is_none());
        tick(300);
        let request = jobs
            .borrow()
            .clone()
            .expect("idle must open the local dashboard without a Jellyfin cover library");
        assert_eq!(request.generation, "photos");
        assert!(app.global::<GlanceView>().get_active());
        data.devices[0].state = "playing".into();
        sync(&data, 301);
        assert!(!app.global::<GlanceView>().get_active());
        controller.borrow_mut().receive(
            &app,
            request.serial,
            Ok(ArtReply::Manifest(vec!["late".into()])),
            sec(302),
        );
        assert!(jobs.borrow().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glance_embedded_service_roundtrips_settings_and_displays_a_local_photo() {
        use crate::{Update, backend};
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("Pictures/PeekBead");
        std::fs::create_dir_all(&folder).unwrap();
        image::RgbImage::from_pixel(436, 648, image::Rgb([40, 170, 190]))
            .save(folder.join("portrait.png"))
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let mut state = crate::DisplayState::new(&app, tx);
        let (updates, received) = std::sync::mpsc::channel();
        let (commands, pending) = tokio::sync::mpsc::channel(2);
        let (_view, visibility) = watch::channel(crate::current_view(&app));
        let view = app.global::<GlanceView>();
        app.show().unwrap();
        let display = async {
            let mut saved = false;
            while !view.get_compact() {
                let Ok(update) = received.try_recv() else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                };
                let mut open = false;
                match &update {
                    Update::Snapshot(data, _) if !saved => {
                        assert_eq!(std::path::Path::new(&data.at_a_glance.folder), folder);
                        let mut options = data.at_a_glance.options();
                        options.slideshow = true;
                        options.second_hand = true;
                        commands.try_send(command(options)).unwrap();
                        commands
                            .try_send(
                                dashboard::command("art-mode", "glance", "180", "90").unwrap(),
                            )
                            .unwrap();
                        saved = true;
                    }
                    Update::Snapshot(data, _) => {
                        open = !view.get_active()
                            && data.at_a_glance.slideshow
                            && data.art_mode.destination() == "glance";
                    }
                    Update::CommandFinished(_, Err(message)) => panic!("{message}"),
                    Update::Offline => panic!("lost service connection"),
                    _ => {}
                }
                state.apply(&app, update, Duration::ZERO);
                if open {
                    for label in ["Display menu", "Modules", "At a Glance"] {
                        press(&app, label);
                    }
                }
            }
            assert!(view.get_second_hand());
            let size = view.get_first().size();
            assert_eq!((size.width, size.height), (218, 324));
            capture(&app, "glance-service.png");

            // A relist must replace the single held image without re-entering.
            image::RgbImage::new(100, 50)
                .save(folder.join("portrait.png"))
                .unwrap();
            let next = Duration::from_secs(180);
            state.art.borrow_mut().tick(&app, next);
            while view.get_second().size().width == 0 {
                if let Ok(update) = received.try_recv() {
                    state.apply(&app, update, next);
                } else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            let size = view.get_second().size();
            assert_eq!((size.width, size.height), (100, 50));
        };
        tokio::select! {
            result = peekbead::serve(listener, temp.path().to_owned(), false) => panic!("service stopped: {result:?}"),
            result = backend::run(port, updates, pending, visibility, jobs) => panic!("client stopped: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), display) => result.expect("dashboard photo deadline"),
        }
    }

    #[test]
    fn glance_manual_module_at_800_by_480() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let mut state = crate::DisplayState::new(&app, tx);
        state.apply(
            &app,
            crate::Update::Snapshot(Box::new(glance_snapshot("local")), Instant::now()),
            Duration::ZERO,
        );
        app.show().unwrap();
        for label in ["Display menu", "Modules", "At a Glance"] {
            press(&app, label);
        }
        assert!(jobs.borrow().is_some());
        assert!(!crate::current_view(&app).art_visible);
        let glance = app.global::<GlanceView>();
        glance.set_seconds(10 * 3600 + 9 * 60 + 18);
        assert!(glance.get_active());
        assert_eq!(glance.get_weather().temperature, "-112°");
        assert_eq!(glance.get_weather().wind, "123 km/h");
        assert_eq!(glance.get_weather().precip, "100% in 4h");
        assert_eq!(
            glance.get_weather().aqi,
            "150 · Unhealthy for sensitive groups"
        );
        capture(&app, "glance-clock.png");
        let mut data = glance_snapshot("local");
        data.devices[0].state = "playing".into();
        data.at_a_glance.second_hand = true;
        let serial = jobs.borrow().as_ref().unwrap().serial;
        state.apply(
            &app,
            crate::Update::Snapshot(Box::new(data), Instant::now()),
            Duration::from_secs(1),
        );
        assert!(glance.get_active());
        assert_eq!(jobs.borrow().as_ref().unwrap().serial, serial);
        assert!(glance.get_second_hand());
        state.art.borrow_mut().receive(
            &app,
            serial,
            Ok(ArtReply::Manifest(vec!["one".into()])),
            Duration::from_secs(1),
        );
        let serial = jobs.borrow().as_ref().unwrap().serial;
        state.art.borrow_mut().receive(
            &app,
            serial,
            Ok(photo("one", false)),
            Duration::from_secs(1),
        );
        assert!(glance.get_compact());
        assert!(!crate::current_view(&app).art_visible);
        capture(&app, "glance-photo.png");
        tap(&app, LogicalPosition::new(400., 418.));
        assert!(!glance.get_active());
        assert_eq!(glance.get_first().size().width, 0);
        assert!(jobs.borrow().is_none());
    }

    fn photo(id: &str, preload: bool) -> ArtReply {
        let (width, height) = if id == "one" { (218, 324) } else { (218, 140) };
        let pixels = image::RgbaImage::from_fn(width, height, |x, y| {
            if id == "one" {
                image::Rgba([x as u8, (y / 2) as u8, 85, 255])
            } else {
                image::Rgba([255, 180, 30, 255])
            }
        });
        ArtReply::Slide {
            id: id.into(),
            preload,
            pixels: Some(cover::Slide {
                cover: pixels,
                fill: Default::default(),
            }),
        }
    }

    struct Session {
        app: NowPlaying,
        jobs: watch::Receiver<Option<ArtJob>>,
        controller: Rc<RefCell<Controller>>,
    }
    impl Session {
        fn new(data: &Snapshot) -> Self {
            let app = touchscreen();
            let (tx, jobs) = watch::channel(None);
            let controller = Controller::install(&app, tx);
            let session = Self {
                app,
                jobs,
                controller,
            };
            session.sync(data, 0);
            session.app.show().unwrap();
            session
        }
        fn sync(&self, data: &Snapshot, t: u64) {
            dashboard::sync(&self.app, data);
            self.controller
                .borrow_mut()
                .sync(&self.app, data, Duration::from_secs(t));
        }
        fn job(&self) -> ArtJob {
            self.jobs.borrow().clone().expect("expected slide job")
        }
        fn reply(&self, r: Result<ArtReply, ArtError>, t: u64) {
            self.controller.borrow_mut().receive(
                &self.app,
                self.job().serial,
                r,
                Duration::from_secs(t),
            );
        }
        fn tick(&self, t: u64) {
            self.controller
                .borrow_mut()
                .tick(&self.app, Duration::from_secs(t));
        }
        fn start(&self) {
            self.app
                .global::<Art>()
                .invoke_request("glance".into(), "".into());
        }
        fn listed(&self, ids: &[&str], t: u64) {
            assert!(matches!(self.job().request, ArtRequest::Manifest));
            self.reply(
                Ok(ArtReply::Manifest(
                    ids.iter().copied().map(String::from).collect(),
                )),
                t,
            );
        }
        fn empty(&self) {
            let g = self.app.global::<GlanceView>();
            assert!(g.get_active());
            assert!(!g.get_compact());
            assert_eq!(g.get_first().size().width, 0);
            assert_eq!(g.get_second().size().width, 0);
        }
    }

    #[test]
    fn glance_idle_requires_uninterrupted_reporting_polling_and_player() {
        let mut data = glance_snapshot("local");
        let s = Session::new(&data);
        let d = s.app.global::<Dashboard>();
        let g = s.app.global::<GlanceView>();
        data.updates_paused = true;
        s.sync(&data, 299);
        data.updates_paused = false;
        s.sync(&data, 300);
        s.tick(599);
        assert!(!g.get_active());
        s.app.global::<Art>().invoke_activity();
        s.tick(600);
        data.devices[0].state = "offline".into();
        s.sync(&data, 899);
        data.devices[0].state = "idle".into();
        s.sync(&data, 900);
        s.tick(1199);
        assert!(!g.get_active());
        d.set_screen("services".into());
        s.tick(1200);
        s.tick(1500);
        assert!(!g.get_active());
        d.set_screen("jellyfin".into());
        d.set_panel("settings".into());
        s.tick(1800);
        assert!(!g.get_active());
        d.set_panel("".into());
        d.set_setup_state("waiting".into());
        s.tick(2100);
        assert!(!g.get_active());
        d.set_setup_state("".into());
        s.tick(2101);
        s.tick(2401);
        s.empty();
        s.listed(&[], 2401);
        s.empty();
        data.updates_paused = true;
        s.sync(&data, 2402);
        assert!(!g.get_active());
    }

    fn unavailable_manifest(source: &str) {
        let mut data = glance_snapshot(source);
        data.art_mode.available = source == "covers";
        let s = Session::new(&data);
        let view = s.app.global::<GlanceView>();
        s.start();
        s.listed(&["one", "two"], 0);
        s.reply(Ok(photo("one", false)), 0);
        s.tick(2);
        s.reply(Ok(photo("two", true)), 2);
        assert!(view.get_first().size().width > 0 && view.get_second().size().width > 0);
        s.tick(5);
        assert!(matches!(s.job().request, ArtRequest::Manifest));
        s.reply(Err(ArtError::Failed("Source unavailable".into())), 5);
        s.empty();
        s.tick(9);
        assert!(s.jobs.borrow().is_none());
        s.tick(10);
        assert!(matches!(s.job().request, ArtRequest::Manifest));
        s.reply(Err(ArtError::Failed("Source unavailable".into())), 10);
        s.empty();
        s.app
            .global::<Dashboard>()
            .invoke_navigate("dashboard".into());
        s.listed(&["one"], 11);
        assert_eq!(view.get_status(), "Source unavailable");
    }

    #[test]
    fn glance_local_manifest_failure_clears_both_layers_until_retry() {
        unavailable_manifest("local");
    }

    #[test]
    fn glance_cover_manifest_failure_clears_both_layers_until_retry() {
        unavailable_manifest("covers");
    }

    #[test]
    fn glance_empty_broken_retry_rotation_and_scope_change() {
        let mut data = glance_snapshot("local");
        let s = Session::new(&data);
        let g = s.app.global::<GlanceView>();
        s.start();
        s.listed(&[], 0);
        s.empty();
        s.tick(4);
        assert!(s.jobs.borrow().is_none());
        s.tick(5);
        s.listed(&["bad"], 5);
        s.reply(
            Ok(ArtReply::Slide {
                id: "bad".into(),
                preload: false,
                pixels: None,
            }),
            5,
        );
        s.empty();
        s.tick(10);
        s.listed(&["one"], 10);
        s.reply(Ok(photo("one", false)), 10);
        let sample = || s.app.window().take_snapshot().unwrap().as_bytes()[4 * (675 + 800 * 240)];
        let first = sample();
        assert!(first < 150);
        s.tick(12);
        assert!(s.jobs.borrow().is_none());
        s.tick(15);
        s.listed(&["one", "two"], 15);
        s.reply(Ok(photo("two", false)), 15);
        assert_eq!(first, sample());
        mock_elapsed_time(Duration::from_secs(1));
        let mid = sample();
        capture(&s.app, "glance-transition.png");
        mock_elapsed_time(Duration::from_secs(1));
        let last = sample();
        assert!(first < mid && mid < last, "fade {first} {mid} {last}");
        s.tick(17);
        assert_eq!(g.get_first().size().width, 0);
        let delayed = s.job();
        data.at_a_glance.source = "covers".into();
        data.at_a_glance.generation = "new".into();
        data.art_mode.available = true;
        s.sync(&data, 18);
        s.empty();
        assert_eq!(s.job().generation, "covers");
        s.controller.borrow_mut().receive(
            &s.app,
            delayed.serial,
            Ok(photo("one", true)),
            Duration::from_secs(19),
        );
        s.empty();
        s.listed(&["cover"], 19);
        let artwork = image::RgbaImage::from_fn(320, 320, |x, y| {
            image::Rgba([((x + y) / 3) as u8, 85, ((320 - x) / 2 + 80) as u8, 255])
        });
        let mut bytes = std::io::Cursor::new(Vec::new());
        artwork
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        s.reply(
            Ok(ArtReply::Slide {
                id: "cover".into(),
                preload: false,
                pixels: cover::Slide::compact(bytes.get_ref(), true),
            }),
            19,
        );
        assert!(!s.app.global::<Art>().get_active());
        assert!(g.get_compact());
        assert_eq!(g.get_first().size().width, 238);
        assert!(
            sample() > 90,
            "replacement cover hidden by old layer: {}",
            sample()
        );
        capture(&s.app, "glance-cover.png");
        data.at_a_glance.slideshow = false;
        data.at_a_glance.generation = "off".into();
        data.glance.location = None;
        s.sync(&data, 20);
        s.empty();
        capture(&s.app, "glance-hint.png");
        assert!(s.jobs.borrow().is_none());
        key(&s.app, Key::Escape);
        assert!(!g.get_active());
    }

    #[test]
    fn glance_jellyfin_lists_on_entry_and_exhaustion_not_each_slide() {
        let s = Session::new(&glance_snapshot("jellyfin"));
        s.start();
        let ids = ["one", "two", "three"];
        s.listed(&ids, 0);
        let mut shown = std::collections::HashSet::new();
        for index in 0..=3 {
            let t = 5 * index;
            if index != 0 {
                s.tick(t - 3);
            }
            let ArtRequest::Slide { id, preload } = s.job().request else {
                panic!()
            };
            assert_eq!(preload, index != 0);
            s.reply(Ok(photo(&id, preload)), t.saturating_sub(3));
            if index == 3 {
                shown.clear();
            }
            assert!(shown.insert(id.clone()));
            if preload {
                s.tick(t);
                if index == 3 {
                    s.listed(&ids, t);
                }
                assert!(matches!(s.job().request, ArtRequest::Validate(v) if v == id));
                s.reply(Ok(ArtReply::Validated), t);
            }
        }
        s.app.global::<Art>().invoke_dismiss();
        s.start();
        s.listed(&["replacement"], 16);
        assert!(matches!(s.job().request, ArtRequest::Slide{id, ..} if id == "replacement"));
    }

    #[test]
    fn glance_jellyfin_renewal_preempts_a_slow_cycle_listing() {
        let mut data = glance_snapshot("jellyfin");
        data.art_mode.interval_seconds = 230;
        let s = Session::new(&data);
        s.start();
        s.listed(&["one"], 0);
        s.reply(Ok(photo("one", false)), 0);
        s.tick(230);
        let listing = s.job();
        assert!(matches!(listing.request, ArtRequest::Manifest));
        s.tick(240);
        assert!(matches!(s.job().request, ArtRequest::Validate(id) if id == "one"));
        s.reply(Ok(ArtReply::Validated), 241);
        s.tick(242);
        assert!(matches!(s.job().request, ArtRequest::Manifest));
        assert_ne!(listing.serial, s.job().serial);
        s.tick(300);
        assert!(s.app.global::<GlanceView>().get_compact());
    }

    #[test]
    fn glance_jellyfin_preload_must_validate_and_revocation_clears_both() {
        let s = Session::new(&glance_snapshot("jellyfin"));
        s.start();
        s.listed(&["one", "two"], 0);
        let ArtRequest::Slide { id, .. } = s.job().request else {
            panic!()
        };
        s.reply(Ok(photo(&id, false)), 0);
        let sample = || s.app.window().take_snapshot().unwrap().as_bytes()[4 * (675 + 800 * 240)];
        let first = sample();
        s.tick(2);
        let ArtRequest::Slide {
            id: next,
            preload: true,
        } = s.job().request
        else {
            panic!()
        };
        s.reply(Ok(photo(&next, true)), 2);
        s.tick(5);
        assert!(matches!(s.job().request, ArtRequest::Validate(v) if v == next));
        s.reply(Err(ArtError::Failed("offline".into())), 5);
        assert_eq!(sample(), first, "unverified preload was shown");
        assert_eq!(s.app.global::<GlanceView>().get_second().size().width, 0);
        s.tick(10);
        assert!(matches!(s.job().request, ArtRequest::Validate(v) if v == next));
        s.reply(Ok(ArtReply::Validated), 10);
        assert_eq!(sample(), first);
        let view = s.app.global::<GlanceView>();
        assert!(view.get_first().size().width > 0 && view.get_second().size().width > 0);
        // A slow renderer may still be blending when the next preload arrives.
        mock_elapsed_time(Duration::from_millis(1800));
        s.tick(12);
        let before = sample();
        s.reply(Ok(photo(&id, true)), 12);
        assert_eq!(
            sample(),
            before,
            "preload leaked through an unfinished fade"
        );
        mock_elapsed_time(Duration::from_millis(200));
        assert_ne!(sample(), first);
        capture(&s.app, "glance-jellyfin.png");
        s.tick(15);
        s.listed(&["one", "two"], 15);
        s.reply(Err(ArtError::Denied), 15);
        s.empty();
    }

    #[test]
    fn glance_single_photo_renewal_recovery_clears_settings_error() {
        let mut data = glance_snapshot("jellyfin");
        data.art_mode.interval_seconds = 3600;
        let s = Session::new(&data);
        let view = s.app.global::<GlanceView>();
        s.start();
        s.listed(&["one"], 0);
        s.reply(Ok(photo("one", false)), 0);
        s.tick(240);
        s.reply(Err(ArtError::Failed("Renewal failed".into())), 240);
        s.tick(255);
        assert!(matches!(s.job().request, ArtRequest::Validate(id) if id == "one"));
        s.reply(Ok(ArtReply::Validated), 255);
        s.tick(300);
        assert!(view.get_compact());
        s.app
            .global::<Dashboard>()
            .invoke_navigate("dashboard".into());
        s.reply(
            Ok(ArtReply::Libraries(vec![crate::backend::Library {
                id: "album".into(),
                name: "Photos".into(),
            }])),
            301,
        );
        s.listed(&["one"], 301);
        assert_eq!(view.get_status(), "");
    }

    #[test]
    fn glance_jellyfin_single_frame_expires_during_hung_renewal_and_offline() {
        let mut data = glance_snapshot("jellyfin");
        data.art_mode.interval_seconds = 3600;
        let s = Session::new(&data);
        s.start();
        s.listed(&["one"], 0);
        s.reply(Ok(photo("one", false)), 1);
        s.tick(240);
        assert!(matches!(s.job().request, ArtRequest::Validate(id) if id == "one"));
        s.reply(Ok(ArtReply::Validated), 241);
        s.tick(300);
        assert!(s.app.global::<GlanceView>().get_compact());
        s.tick(480);
        let late = s.job();
        s.tick(540);
        s.empty();
        s.controller.borrow_mut().receive(
            &s.app,
            late.serial,
            Ok(ArtReply::Validated),
            Duration::from_secs(541),
        );
        s.empty();
        s.tick(4140);
        s.listed(&["one"], 4140);
        s.reply(Ok(photo("one", false)), 4140);
        s.controller.borrow_mut().offline(&s.app);
        s.tick(4430);
        assert!(s.app.global::<GlanceView>().get_compact());
        s.tick(4440);
        s.empty();
        assert!(s.jobs.borrow().is_none());
    }

    #[test]
    fn glance_settings_touch_and_generation_guard() {
        let mut data = glance_snapshot("local");
        data.at_a_glance.slideshow = false;
        data.at_a_glance.library_id.clear();
        let s = Session::new(&data);
        let app = &s.app;
        let saved = Rc::new(RefCell::new(None));
        let out = saved.clone();
        app.global::<GlanceView>()
            .on_save(move |options| *out.borrow_mut() = Some(crate::at_a_glance::command(options)));
        for label in [
            "Display menu",
            "Settings",
            "At a Glance",
            "Second hand: Off",
            "Slideshow: Off",
        ] {
            press(app, label);
        }
        s.listed(&[], 0);
        capture(app, "glance-settings.png");
        assert!(
            app.global::<GlanceView>()
                .get_status()
                .contains("No photos")
        );
        press(app, "Jellyfin photos");
        assert!(matches!(s.job().request, ArtRequest::Libraries));
        s.reply(
            Ok(ArtReply::Libraries(
                serde_json::from_value(
                    json!([{"id":"l1","name":"One"},{"id":"l2","name":"My photos"}]),
                )
                .unwrap(),
            )),
            1,
        );
        press(app, "Choose a library");
        press(app, "My photos");
        capture(app, "glance-library.png");
        press(app, "Save");
        let cmd = saved.borrow_mut().take().unwrap();
        assert_eq!(cmd.endpoint, "at-a-glance");
        assert_eq!(
            cmd.payload,
            json!({"slideshow":true,"source":"jellyfin","secondHand":true,"generation":"photos","libraryId":"l2"})
        );
        press(app, "My photos");
        data.at_a_glance.source = "covers".into();
        data.at_a_glance.generation = "replacement".into();
        s.sync(&data, 2);
        assert_eq!(app.global::<GlanceView>().get_libraries().row_count(), 0);
        press(app, "Back");
        press(app, "Idle & Art Mode");
        press(app, "Off");
        let out = saved.clone();
        app.global::<Dashboard>().on_send(move |action, a, b, c| {
            *out.borrow_mut() = dashboard::command(&action, &a, &b, &c)
        });
        press(app, "Save");
        assert_eq!(
            saved.borrow_mut().take().unwrap().payload,
            json!({"idleMode":"off","intervalSeconds":5,"maxAgeDays":73})
        );
    }

    #[test]
    fn glance_expiry_timer_ignores_wall_clock_rollback_and_stalled_manifest() {
        let s = Session::new(&glance_snapshot("jellyfin"));
        s.start();
        s.listed(&["one"], 0);
        s.reply(Ok(photo("one", false)), 0);
        let g = s.app.global::<GlanceView>();
        g.set_seconds(43200);
        s.tick(5);
        let stale = s.job();
        g.set_seconds(20);
        mock_elapsed_time(Duration::from_secs(300));
        s.empty();
        s.controller.borrow_mut().receive(
            &s.app,
            stale.serial,
            Ok(ArtReply::Manifest(vec!["one".into()])),
            Duration::from_secs(301),
        );
        s.empty();
        assert!(s.jobs.borrow().is_none());
    }

    #[test]
    fn glance_missing_fields_and_air_only_preserve_player_compatibility() {
        let mut data = glance_snapshot("local");
        data.glance = serde_json::from_value(json!({
            "location":{"label":"York"},"unit":"F","status":"stale",
            "observation":{"temperature":12.0,"code":1,"day":true},
            "details":{"aqi":32,"aqiStale":true,"precip":0,"precipHours":2,"wind":13}
        }))
        .unwrap();
        let s = Session::new(&data);
        s.start();
        s.listed(&[], 0);
        let g = s.app.global::<GlanceView>();
        assert_eq!(s.app.get_weather_label(), "Cloudy, ~12°F");
        let partial = g.get_weather();
        assert_eq!(partial.precip, "0%");
        assert_eq!(partial.wind, "13 mph");
        assert_eq!(partial.temperature, "—");
        assert_eq!(partial.aqi, "32 · Good");
        assert!(partial.aqi_stale && !partial.stale);
        capture(&s.app, "glance-partial.png");
        let mut legacy = json!({"location":{"label":"York"},"unit":"F",
            "observation":{"temperature":15.0,"code":0},"details":null});
        data.glance = serde_json::from_value(legacy.clone()).unwrap();
        s.sync(&data, 1);
        assert_eq!(g.get_weather().temperature, "—");
        legacy.as_object_mut().unwrap().remove("details");
        data.glance = serde_json::from_value(legacy).unwrap();
        s.sync(&data, 2);
        assert_eq!(g.get_weather().temperature, "15°");
    }

    #[test]
    fn glance_verified_replacement_cuts_short_a_nearly_expired_fade() {
        let mut data = glance_snapshot("jellyfin");
        data.art_mode.interval_seconds = 295;
        let s = Session::new(&data);
        s.start();
        s.listed(&["one"], 0);
        s.reply(Ok(photo("one", false)), 0);
        s.tick(240);
        s.reply(Err(ArtError::Failed("offline".into())), 240);
        s.tick(295);
        s.reply(Err(ArtError::Failed("offline".into())), 295);
        s.tick(296);
        s.listed(&["one", "two"], 296);
        s.reply(Ok(photo("two", false)), 299);
        s.tick(300);

        let view = s.app.global::<GlanceView>();
        assert_eq!(view.get_first().size().height, 140);
        assert_eq!(view.get_second().size().width, 0);
    }

    #[test]
    fn glance_revocation_generation_churn_waits_for_interval_and_no_library_loop() {
        let mut data = glance_snapshot("jellyfin");
        let s = Session::new(&data);
        s.start();
        s.listed(&["one"], 0);
        s.reply(Ok(photo("one", false)), 0);
        data.at_a_glance.generation = "revoked".into();
        s.sync(&data, 1);
        s.empty();
        s.tick(5);
        assert!(s.jobs.borrow().is_none());
        s.tick(6);
        s.reply(Err(ArtError::Denied), 6);
        data.at_a_glance.generation = "again".into();
        s.sync(&data, 6);
        assert!(s.jobs.borrow().is_none());
        s.app
            .global::<Dashboard>()
            .invoke_navigate("dashboard".into());
        assert!(matches!(s.job().request, ArtRequest::Libraries));
        s.reply(Err(ArtError::Denied), 6);
        data.art_mode.generation = "covers-only".into();
        s.sync(&data, 7);
        assert!(s.jobs.borrow().is_none());
        data.at_a_glance.generation = "expired".into();
        s.sync(&data, 8);
        assert!(s.jobs.borrow().is_none());
    }
}
