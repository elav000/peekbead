use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, SystemTime},
};

use slint::{ComponentHandle, ModelRc, VecModel, platform::WindowEvent};
use tokio::sync::watch;

use crate::{
    Art, ArtAlbum, ArtLayer, ArtThumb, Dashboard, GlanceView, NowPlaying, PhotoLibrary,
    art_mode::{Frame, Settings},
    at_a_glance,
    backend::{ArtError, ArtJob, ArtReply, ArtRequest, Media, Snapshot},
    cover, dashboard,
};

const PAGE: usize = 15;
const FADE: Duration = Duration::from_secs(2);
const PHOTO_ACCESS: Duration = Duration::from_secs(300);
const EXPIRED: &str = "Photo access expired.";
const UNAVAILABLE: &str = "Art Mode unavailable. Check your Jellyfin connection.";
const RECONNECTING: &str = "PeekBead is reconnecting.";
const EMPTY: &str =
    "No usable covers yet. Play music on Jellyfin or choose an album to save its cover.";

fn picker(panel: &str) -> bool {
    matches!(panel, "art" | "albums" | "art-search" | "art-results")
}

#[derive(Clone, Copy)]
struct AccessStart {
    monotonic: Duration,
    wall: SystemTime,
}

pub struct Controller {
    frame: Frame,
    settings: Settings,
    glance: at_a_glance::Settings,
    issue: String,
    now: Duration,
    wall_time: fn() -> SystemTime,
    requested_at: AccessStart,
    pending_photo: Option<slint::Image>,
    authorized_at: Option<AccessStart>,
    expiry: slint::Timer,
    controller: std::rc::Weak<RefCell<Self>>,
    renew_after: Duration,
    connected: bool,
    selected: Option<String>,
    idle: bool,
    playing: bool,
    ids: Vec<String>,
    serial: u64,
    jobs: watch::Sender<Option<ArtJob>>,
}

impl Controller {
    pub fn install(window: &NowPlaying, jobs: watch::Sender<Option<ArtJob>>) -> Rc<RefCell<Self>> {
        let controller = Rc::new_cyclic(|weak| {
            RefCell::new(Self {
                controller: weak.clone(),
                expiry: slint::Timer::default(),
                frame: Frame::default(),
                settings: Settings::default(),
                glance: Default::default(),
                issue: String::new(),
                now: Duration::ZERO,
                wall_time: SystemTime::now,
                requested_at: AccessStart {
                    monotonic: Duration::ZERO,
                    wall: SystemTime::UNIX_EPOCH,
                },
                pending_photo: None,
                authorized_at: None,
                renew_after: Duration::ZERO,
                connected: false,
                selected: None,
                idle: false,
                playing: false,
                ids: Vec::new(),
                serial: 0,
                jobs,
            })
        });
        let art = window.global::<Art>();
        let weak = window.as_weak();
        let state = controller.clone();
        window.global::<Dashboard>().on_navigate(move |panel| {
            let window = weak.unwrap();
            let mut state = state.borrow_mut();
            let editing =
                panel == "art-search" && window.global::<Dashboard>().get_panel() == "art-results";
            state.exit(&window);
            if !editing {
                window.global::<Art>().set_query("".into());
            }
            dashboard::navigate(&window, &panel);
            if panel == "dashboard" {
                state.open_settings(&window);
            } else if picker(&panel) && !state.available() {
                state.unavailable(&window, UNAVAILABLE);
            } else if panel == "albums" {
                state.start(&window, ArtRequest::Manifest);
            }
        });
        let weak = window.as_weak();
        let state = controller.clone();
        window.global::<GlanceView>().on_dial(at_a_glance::dial);
        window
            .global::<GlanceView>()
            .on_refresh(move |libraries| state.borrow_mut().probe(&weak.unwrap(), libraries));
        let weak = window.as_weak();
        let state = controller.clone();
        art.on_request(move |action, value| {
            state.borrow_mut().request(&weak.unwrap(), &action, &value)
        });
        let weak = window.as_weak();
        let state = controller.clone();
        art.on_dismiss(move || state.borrow_mut().exit(&weak.unwrap()));
        let weak = window.as_weak();
        let state = controller.clone();
        art.on_activity(move || state.borrow_mut().activity(&weak.unwrap()));
        let weak = window.as_weak();
        art.on_type_key(move |text| {
            let app = weak.unwrap();
            app.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            app.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        });
        controller
    }

    fn available(&self) -> bool {
        self.connected && self.settings.available && !self.settings.generation.is_empty()
    }

    fn activity(&mut self, window: &NowPlaying) {
        self.frame.activity();
        if self.frame.automatic()
            && !self.frame.active()
            && !window.global::<GlanceView>().get_active()
        {
            self.exit(window);
        }
    }

    fn clear_grid(window: &NowPlaying) {
        let art = window.global::<Art>();
        art.set_thumbnails(ModelRc::default());
        art.set_albums(ModelRc::default());
        art.set_offset(0);
        art.set_count(0);
    }

    fn clear_slides(&mut self, window: &NowPlaying) {
        self.jobs.send_replace(None);
        self.frame.clear_slides(self.now);
        self.pending_photo = None;
        self.expiry.stop();
        self.authorized_at = None;
        self.renew_after = Duration::ZERO;
        let glance = window.global::<GlanceView>();
        glance.set_compact(false);
        glance.set_first(Default::default());
        glance.set_second(Default::default());
        self.ids.clear();
        Self::clear_grid(window);
        let art = window.global::<Art>();
        art.set_active(false);
        art.set_upper(false);
        art.set_first(ArtLayer::default());
        art.set_second(ArtLayer::default());
    }

    fn exit(&mut self, window: &NowPlaying) {
        self.clear_slides(window);
        self.frame.exit();
        let glance = window.global::<GlanceView>();
        glance.set_active(false);
        glance.set_libraries(ModelRc::default());
        glance.set_library_name("".into());
    }

    fn open_settings(&mut self, window: &NowPlaying) {
        let view = window.global::<GlanceView>();
        view.set_libraries(ModelRc::default());
        view.set_library_name("".into());
        view.set_draft(self.glance.options());
        view.set_folder(self.glance.folder.as_str().into());
        self.probe(window, true);
    }

    fn probe(&mut self, window: &NowPlaying, list_libraries: bool) {
        self.jobs.send_replace(None);
        let view = window.global::<GlanceView>();
        let draft = view.get_draft();
        let status = if !self.connected || draft.generation.is_empty() {
            RECONNECTING
        } else if draft.source == "jellyfin" && list_libraries {
            view.set_libraries(ModelRc::default());
            view.set_library_name("".into());
            self.start(window, ArtRequest::Libraries);
            "Looking for photo libraries…"
        } else if draft.source == "jellyfin" && draft.library_id.is_empty() {
            "Choose a photo library."
        } else if !draft.slideshow {
            ""
        } else if draft.source != self.glance.source || draft.library_id != self.glance.library_id {
            "Save to check this source."
        } else if draft.source == "covers" && !self.available() {
            "Connect to Jellyfin to use album covers."
        } else {
            self.start(window, ArtRequest::Manifest);
            "Checking source…"
        };
        view.set_status(status.into());
    }

    fn settings_reply(&mut self, window: &NowPlaying, result: Result<ArtReply, ArtError>) {
        let view = window.global::<GlanceView>();
        let draft = view.get_draft();
        let message = match result {
            Err(ArtError::Denied) if draft.source == "local" => {
                "Check that the photo folder exists and is readable."
            }
            Err(ArtError::Denied) => {
                "Access unavailable. Check your Jellyfin sign-in and library permissions."
            }
            Err(ArtError::Failed(error)) => {
                view.set_status(error.into());
                return;
            }
            Ok(ArtReply::Libraries(items)) => {
                let selected = items
                    .iter()
                    .find(|item| item.id == draft.library_id.as_str());
                let missing = selected.is_none() && !draft.library_id.is_empty();
                if let Some(item) = selected {
                    view.set_library_name(item.name.as_str().into());
                }
                let rows = items
                    .into_iter()
                    .map(|item| PhotoLibrary {
                        id: item.id.into(),
                        name: item.name.into(),
                    })
                    .collect::<Vec<_>>();
                if rows.is_empty() {
                    "No photo libraries are available to this account."
                } else {
                    view.set_libraries(Rc::new(VecModel::from(rows)).into());
                    if missing {
                        "Saved library unavailable. Choose another library."
                    } else {
                        self.probe(window, false);
                        return;
                    }
                }
            }
            Ok(ArtReply::Manifest(ids)) if !ids.is_empty() => &self.issue,
            Ok(ArtReply::Manifest(_)) if draft.source == "covers" => "No saved album covers.",
            Ok(ArtReply::Manifest(_)) => "No photos found.",
            _ => return,
        };
        view.set_status(message.into());
    }

    fn unavailable(&mut self, window: &NowPlaying, message: &str) {
        self.exit(window);
        window.global::<Art>().set_query("".into());
        let dashboard = window.global::<Dashboard>();
        if picker(&dashboard.get_panel()) {
            dashboard::navigate(window, "art");
            dashboard.set_notice(message.into());
        }
    }

    pub fn offline(&mut self, window: &NowPlaying) {
        self.connected = false;
        self.idle = false;
        self.playing = false;
        self.frame.activity();
        let view = window.global::<GlanceView>();
        if self.frame.active() || view.get_active() {
            // Hold only until the independent photo deadline; never advance offline.
            self.jobs.send_replace(None);
        } else {
            self.unavailable(window, RECONNECTING);
            view.set_status(RECONNECTING.into());
        }
    }

    pub fn sync(&mut self, window: &NowPlaying, snapshot: &Snapshot, now: Duration) {
        self.now = now;
        let changed = snapshot.art_mode.generation != self.settings.generation
            || snapshot.art_mode.available != self.settings.available;
        let destination_changed = self.settings.destination() != snapshot.art_mode.destination();
        let next = &snapshot.at_a_glance;
        let generation_changed = next.generation != self.glance.generation;
        let layout_changed = next.source != self.glance.source
            || next.slideshow != self.glance.slideshow
            || next.library_id != self.glance.library_id;
        let seconds_changed = next.second_hand != self.glance.second_hand;
        self.settings = snapshot.art_mode.clone();
        self.glance.clone_from(next);
        let dashboard = window.global::<Dashboard>();
        let view = window.global::<GlanceView>();
        let reconnect = !self.connected;
        self.connected = true;
        view.set_second_hand(next.second_hand);
        if reconnect && dashboard.get_panel() == "art" && dashboard.get_notice() == RECONNECTING {
            dashboard.set_notice("".into());
        }
        let selected_changed = self.selected != snapshot.selected;
        if destination_changed || selected_changed {
            self.selected.clone_from(&snapshot.selected);
            self.frame.activity();
            if self.frame.automatic()
                && (destination_changed || view.get_active() || !self.frame.active())
            {
                self.exit(window);
            }
        }
        let state = snapshot
            .selected()
            .filter(|_| snapshot.status == "ready" && !snapshot.updates_paused)
            .map(|d| d.state.as_str());
        self.idle = matches!(state, Some("paused" | "idle"));
        self.playing = state == Some("playing");
        let slides_changed =
            layout_changed || generation_changed || (changed && next.source == "covers");
        if slides_changed {
            self.issue.clear();
        }
        if view.get_active() {
            if slides_changed {
                self.clear_slides(window);
                if generation_changed && !layout_changed && next.source == "jellyfin" {
                    // A denied relist can itself rotate generation. Do not create a retry loop.
                    self.issue = "Photo access changed. Check your Jellyfin library.".into();
                } else {
                    self.start_glance(window);
                }
            } else if reconnect && !self.frame.active() {
                self.start_glance(window);
            }
        } else if dashboard.get_panel() == "dashboard" {
            if reconnect || layout_changed || generation_changed {
                if !reconnect && !layout_changed && view.get_draft().source == "jellyfin" {
                    self.jobs.send_replace(None);
                    view.set_draft(next.options());
                    view.set_libraries(ModelRc::default());
                    view.set_library_name("".into());
                    view.set_status("Access changed. Select Jellyfin photos to try again.".into());
                } else {
                    self.open_settings(window);
                }
            } else {
                if changed && view.get_draft().source == "covers" {
                    self.probe(window, false);
                }
                if seconds_changed {
                    let mut draft = view.get_draft();
                    draft.second_hand = next.second_hand;
                    view.set_draft(draft);
                }
            }
        } else if changed
            && (self.settings.destination() != "glance"
                || self.frame.active()
                || picker(&dashboard.get_panel()))
        {
            self.unavailable(
                window,
                if self.available() {
                    "Jellyfin connection changed. Choose again."
                } else {
                    UNAVAILABLE
                },
            );
        }
        self.tick(window, now);
    }

    fn start_glance(&mut self, window: &NowPlaying) {
        let view = window.global::<GlanceView>();
        if !view.get_active() {
            dashboard::navigate(window, "");
            view.set_active(true);
            window.invoke_focus_frame();
            dashboard::clock(window);
        }
        view.set_covers(self.glance.source == "covers");
        if self.glance.slideshow && self.connected && (!view.get_covers() || self.available()) {
            self.start(window, ArtRequest::Manifest);
        }
    }

    fn remaining(&self, start: AccessStart) -> Duration {
        // Linux's monotonic clock stops during suspend; wall time can roll back.
        // Neither clock may extend access beyond five minutes from the request.
        let elapsed = self.now.saturating_sub(start.monotonic);
        let wall = (self.wall_time)()
            .duration_since(start.wall)
            .unwrap_or_default();
        PHOTO_ACCESS.saturating_sub(elapsed.max(wall))
    }

    fn authorize(&mut self, window: &NowPlaying) -> bool {
        let remaining = self.remaining(self.requested_at);
        if remaining.is_zero() {
            self.expire(window);
            return false;
        }
        self.authorized_at = Some(self.requested_at);
        self.renew_after = Duration::ZERO;
        let state = self.controller.clone();
        let weak = window.as_weak();
        let end = self.now + remaining;
        self.expiry
            .start(slint::TimerMode::SingleShot, remaining, move || {
                if let (Some(state), Some(window)) = (state.upgrade(), weak.upgrade()) {
                    let mut state = state.borrow_mut();
                    state.now = end;
                    state.expire(&window);
                }
            });
        true
    }

    fn expire(&mut self, window: &NowPlaying) {
        self.clear_slides(window);
        self.issue = EXPIRED.into();
    }

    fn expired(&mut self, window: &NowPlaying) -> bool {
        if self
            .authorized_at
            .is_some_and(|start| self.remaining(start).is_zero())
        {
            self.expire(window);
            return true;
        }
        false
    }

    pub fn tick(&mut self, window: &NowPlaying, now: Duration) {
        self.now = now;
        if self.expired(window) {
            return;
        }
        let dashboard = window.global::<Dashboard>();
        let glance = window.global::<GlanceView>().get_active();
        let destination = self.settings.destination();
        let host = destination != "off"
            && window.get_visible_view()
            && !window.get_menu_open()
            && dashboard.get_panel().is_empty()
            && dashboard.get_screen() == "jellyfin"
            && !matches!(dashboard.get_setup_state().as_str(), "waiting" | "starting");
        let automatic = self.frame.automatic();
        if automatic && (!host || (glance && self.connected && !self.idle)) {
            self.exit(window);
            return;
        }
        if !self.connected {
            return;
        }
        self.frame.tick(
            now,
            host && (destination == "glance" || self.available()) && self.idle,
            self.playing,
        );
        if automatic && !self.frame.automatic() {
            self.exit(window);
            return;
        }
        if !automatic && self.frame.automatic() {
            if destination == "glance" {
                self.start_glance(window);
            } else {
                self.start(window, ArtRequest::Manifest);
            }
            return;
        }
        // A slow cycle listing must not block renewal. Replacing its job cancels
        // the request; the next tick after renewal resumes the overdue rotation.
        if let Some(start) = self.authorized_at
            && self.remaining(start) <= Duration::from_secs(60)
            && now >= self.renew_after
            && self
                .jobs
                .borrow()
                .as_ref()
                .is_none_or(|job| matches!(job.request, ArtRequest::Manifest))
        {
            self.start(
                window,
                ArtRequest::Validate(self.frame.current().unwrap().into()),
            );
            return;
        }
        if self.jobs.borrow().is_some() || self.frame.pinned() {
            return;
        }
        let rotating = if glance {
            self.glance.slideshow && (self.glance.source != "covers" || self.available())
        } else {
            self.available() && self.frame.active()
        };
        if rotating {
            let elapsed = now.saturating_sub(self.frame.shown_at);
            if elapsed >= Duration::from_secs(self.settings.interval_seconds.max(5)) {
                if glance && self.glance.source == "jellyfin" && !self.frame.exhausted(&self.ids) {
                    self.advance(window, true, now);
                } else {
                    self.start(window, ArtRequest::Manifest);
                }
            } else if self.frame.needs_preload && elapsed >= FADE {
                // Reuse the outgoing layer only once the two-second fade has finished.
                self.frame.needs_preload = false;
                self.draw(window, true, now);
            }
        }
    }

    fn start(&mut self, window: &NowPlaying, request: ArtRequest) {
        if picker(&window.global::<Dashboard>().get_panel()) {
            window.global::<Dashboard>().set_notice(
                if matches!(request, ArtRequest::Search(_)) {
                    "Searching Jellyfin…"
                } else {
                    "Loading covers…"
                }
                .into(),
            );
        }
        let view = window.global::<GlanceView>();
        let media = if window.global::<Dashboard>().get_panel() == "dashboard" {
            if view.get_draft().source == "covers" {
                Media::Covers
            } else {
                Media::Photos
            }
        } else if view.get_active() {
            if view.get_covers() {
                Media::Covers
            } else {
                Media::Photos
            }
        } else {
            Media::Fullscreen
        };
        self.requested_at = AccessStart {
            monotonic: self.now,
            wall: (self.wall_time)(),
        };
        self.serial += 1;
        self.jobs.send_replace(Some(ArtJob {
            serial: self.serial,
            media,
            generation: if media == Media::Photos {
                self.glance.generation.clone()
            } else {
                self.settings.generation.clone()
            },
            request,
        }));
    }

    fn request(&mut self, window: &NowPlaying, action: &str, value: &str) {
        if action == "glance" {
            self.exit(window);
            self.frame.enter_manual();
            self.start_glance(window);
            return;
        }
        if !self.available() {
            self.unavailable(window, UNAVAILABLE);
            return;
        }
        let art = window.global::<Art>();
        match action {
            "slideshow" => {
                self.frame.enter_manual();
                self.start(window, ArtRequest::Manifest);
            }
            "pin" => self.start(window, ArtRequest::Pin(value.into())),
            "display" => {
                self.frame.enter_pinned();
                self.start(
                    window,
                    ArtRequest::Slide {
                        id: value.into(),
                        preload: false,
                    },
                );
            }
            "search" => {
                let query = value.trim();
                if !(1..=120).contains(&query.chars().count()) {
                    window
                        .global::<Dashboard>()
                        .set_notice("Enter an album title of 1–120 characters.".into());
                    return;
                }
                dashboard::navigate(window, "art-results");
                self.start(window, ArtRequest::Search(query.into()));
            }
            "previous" => self.page(window, (art.get_offset() as usize).saturating_sub(PAGE)),
            "next" => self.page(window, art.get_offset() as usize + PAGE),
            _ => {}
        }
    }

    fn page(&mut self, window: &NowPlaying, offset: usize) {
        let art = window.global::<Art>();
        art.set_offset(offset as i32);
        art.set_count(self.ids.len() as i32);
        art.set_thumbnails(ModelRc::default());
        if self.ids.is_empty() {
            window.global::<Dashboard>().set_notice(
                "No saved covers. Play music or search Jellyfin by album title.".into(),
            );
        } else {
            self.start(
                window,
                ArtRequest::Thumbnails(self.ids.iter().skip(offset).take(PAGE).cloned().collect()),
            );
        }
    }

    fn stage(&self, window: &NowPlaying, layer: ArtLayer) {
        let art = window.global::<Art>();
        let view = window.global::<GlanceView>();
        let first = !self.frame.active() || art.get_upper();
        if view.get_active() {
            if first {
                view.set_first(layer.cover);
            } else {
                view.set_second(layer.cover);
            }
        } else if first {
            art.set_first(layer);
        } else {
            art.set_second(layer);
        }
    }

    fn advance(&mut self, window: &NowPlaying, private: bool, now: Duration) {
        if private && let Some(id) = self.frame.preloaded.clone() {
            self.start(window, ArtRequest::Validate(id));
        } else if let Some(id) = self.frame.preloaded.take() {
            self.show(window, id, now);
        } else {
            self.draw(window, false, now);
        }
    }

    fn draw(&mut self, window: &NowPlaying, preload: bool, now: Duration) {
        // Drop faded-out or evicted pixels before decoding another full cover.
        self.stage(window, ArtLayer::default());
        if let Some(id) = self.frame.next(&self.ids) {
            self.start(window, ArtRequest::Slide { id, preload });
        } else if !preload {
            if self
                .ids
                .iter()
                .any(|id| Some(id.as_str()) == self.frame.current())
            {
                self.frame.shown_at = now;
            } else if window.global::<GlanceView>().get_active() {
                self.issue = if self.glance.source == "covers" {
                    EMPTY
                } else if self.ids.is_empty() {
                    "No photos found."
                } else {
                    "No usable photos. Check the image files."
                }
                .into();
                self.clear_slides(window);
            } else {
                self.exit(window);
                if window.global::<Dashboard>().get_panel() == "art" {
                    window.global::<Dashboard>().set_notice(EMPTY.into());
                }
            }
        }
    }

    fn failed(&mut self, window: &NowPlaying, message: &str, now: Duration) {
        if self.frame.active() {
            self.frame.shown_at = now;
        } else {
            self.frame.exit();
            let dashboard = window.global::<Dashboard>();
            if picker(&dashboard.get_panel()) {
                dashboard.set_notice(message.into());
            }
        }
    }

    fn show(&mut self, window: &NowPlaying, id: String, now: Duration) {
        let art = window.global::<Art>();
        let view = window.global::<GlanceView>();
        let cut = self
            .authorized_at
            .is_some_and(|start| self.remaining(start) <= FADE);
        if view.get_active() {
            self.issue.clear();
            if self.glance.source == "jellyfin" && !self.authorize(window) {
                return;
            }
            view.set_compact(true);
        }
        if cut {
            // Do not fade an outgoing photo past its own authorization deadline.
            if !art.get_upper() {
                view.set_first(view.get_second());
            }
            view.set_second(Default::default());
            art.set_upper(false);
        } else if self.frame.active() {
            art.set_upper(!art.get_upper());
        } else if !view.get_active() {
            Self::clear_grid(window);
            if self.frame.pinned() {
                self.ids.clear();
            }
            art.set_query("".into());
            dashboard::navigate(window, "");
            art.set_active(true);
            window.invoke_focus_frame();
        }
        self.frame.show(id, now);
    }

    pub fn receive(
        &mut self,
        window: &NowPlaying,
        serial: u64,
        result: Result<ArtReply, ArtError>,
        now: Duration,
    ) {
        self.now = now;
        if self.expired(window) {
            return;
        }
        let Some(job) = self.jobs.borrow().clone() else {
            return;
        };
        if job.serial != serial {
            return;
        }
        self.jobs.send_replace(None);
        if window.global::<Dashboard>().get_panel() == "dashboard" {
            self.settings_reply(window, result);
            return;
        }
        let glance = window.global::<GlanceView>().get_active();
        let private = glance && self.glance.source == "jellyfin";
        let renewing = matches!(&job.request, ArtRequest::Validate(id) if Some(id.as_str()) == self.frame.current());
        let dashboard = window.global::<Dashboard>();
        let art = window.global::<Art>();
        if picker(&dashboard.get_panel()) {
            dashboard.set_notice("".into());
        }
        match result {
            Err(ArtError::Denied) if glance => {
                self.clear_slides(window);
                self.issue = if self.glance.source == "local" {
                    "Check the photo folder."
                } else {
                    "Check your Jellyfin sign-in and library permissions."
                }
                .into();
            }
            Err(ArtError::Failed(message)) if glance => {
                self.issue = message;
                if renewing {
                    self.renew_after = now + Duration::from_secs(15);
                } else if !self.frame.active()
                    || (!private && matches!(job.request, ArtRequest::Manifest))
                {
                    self.clear_slides(window);
                } else {
                    self.frame.shown_at = now;
                }
            }
            Ok(ArtReply::Validated) if renewing => {
                self.issue.clear();
                self.authorize(window);
            }
            Ok(ArtReply::Validated) => {
                if let (Some(id), Some(cover)) =
                    (self.frame.preloaded.take(), self.pending_photo.take())
                {
                    self.stage(
                        window,
                        ArtLayer {
                            cover,
                            ..Default::default()
                        },
                    );
                    self.show(window, id, now);
                }
            }
            Ok(ArtReply::Libraries(_)) => {}
            Err(ArtError::Denied) => self.unavailable(window, UNAVAILABLE),
            Err(ArtError::Failed(message)) => self.failed(window, &message, now),
            Ok(ArtReply::Manifest(ids)) if dashboard.get_panel() == "albums" => {
                self.ids = ids;
                self.page(window, 0);
            }
            Ok(ArtReply::Thumbnails(images)) => {
                let rows = self
                    .ids
                    .iter()
                    .skip(art.get_offset() as usize)
                    .zip(images)
                    .map(|(id, image)| ArtThumb {
                        id: id.as_str().into(),
                        cover: image.as_ref().map(cover::image).unwrap_or_default(),
                    })
                    .collect::<Vec<_>>();
                art.set_thumbnails(Rc::new(VecModel::from(rows)).into());
            }
            Ok(ArtReply::Albums(albums)) => {
                if albums.is_empty() {
                    dashboard.set_notice("No matching albums with covers.".into());
                }
                let rows = albums
                    .into_iter()
                    .map(|album| ArtAlbum {
                        id: album.id.into(),
                        title: album.title.into(),
                        artist: album.artist.into(),
                    })
                    .collect::<Vec<_>>();
                art.set_albums(Rc::new(VecModel::from(rows)).into());
            }
            Ok(ArtReply::Pinned(id)) => self.request(window, "display", &id),
            Ok(ArtReply::Manifest(ids)) => {
                if private
                    && self
                        .frame
                        .current()
                        .is_some_and(|current| !ids.iter().any(|id| id == current))
                {
                    self.clear_slides(window);
                    self.issue = "Photo removed from the library.".into();
                    return;
                }
                self.frame.refresh(&ids);
                if self.frame.preloaded.is_none() {
                    self.pending_photo = None;
                }
                self.ids = ids;
                self.advance(window, private, now);
            }
            Ok(ArtReply::Slide {
                id,
                preload,
                pixels: None,
            }) => {
                if self.frame.pinned() {
                    self.failed(window, "Cover unavailable. Choose another album.", now);
                } else {
                    self.frame.broken.insert(id);
                    self.draw(window, preload, now);
                }
            }
            Ok(ArtReply::Slide {
                id,
                preload,
                pixels: Some(slide),
            }) => {
                let layer = ArtLayer {
                    cover: cover::image(&slide.cover),
                    fill: if glance {
                        Default::default()
                    } else {
                        cover::image(&slide.fill)
                    },
                };
                if private && preload {
                    // Keep unverified photos out of both rendered layers. Even the
                    // lower layer can show through a slow, unfinished fade.
                    self.pending_photo = Some(layer.cover);
                } else {
                    self.stage(window, layer);
                }
                if preload {
                    self.frame.preloaded = Some(id);
                } else {
                    self.show(window, id, now);
                }
            }
        }
    }
}

#[cfg(test)]
mod art_mode_native {
    use super::*;
    use crate::backend::Album;
    use crate::ui_tests::{capture, key, press, tap, touchscreen};
    use i_slint_backend_testing::mock_elapsed_time;
    use serde_json::json;
    use slint::{
        LogicalPosition, Model,
        platform::{Key, WindowEvent},
    };
    use std::time::Instant;

    fn snapshot(state: &str, generation: &str) -> Snapshot {
        serde_json::from_value(json!({
            "status":"ready", "selected":"desk", "devices":[{"id":"desk", "state":state,
            "canControlPlayback":true,"playback":{"title":"Moon"}}],
            "artMode":{"available":true,"generation":generation,"automatic":true,"intervalSeconds":5,"maxAgeDays":73}
        })).unwrap()
    }

    fn slide(id: &str, preload: bool, white: bool) -> ArtReply {
        let mut pixels = cover::Slide::decode(include_bytes!("../../web/demo-cover.webp")).unwrap();
        if white {
            pixels.cover.fill(255);
        }
        ArtReply::Slide {
            id: id.into(),
            preload,
            pixels: Some(pixels),
        }
    }

    #[test]
    fn pinned_stays_touch_keyboard_search_and_consumed_exit_at_800_by_480() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let mut state = crate::DisplayState::new(&app, tx);
        let now = Duration::ZERO;
        state.apply(
            &app,
            crate::Update::Snapshot(Box::new(snapshot("paused", "a")), Instant::now()),
            now,
        );
        let commands = Rc::new(RefCell::new(Vec::new()));
        let log = commands.clone();
        app.on_control(move |action| log.borrow_mut().push(action));
        app.show().unwrap();
        let art = app.global::<Art>();
        for label in [
            "Display menu",
            "Modules",
            "Art Mode",
            "Choose an album",
            "Search Jellyfin",
            "a",
            "Clear",
            "m",
            "o",
            "o",
            "m",
            "Backspace",
            "n",
            ",",
            "Space",
            "2",
        ] {
            press(&app, label);
        }
        assert_eq!(art.get_query(), "moon, 2");
        assert!(jobs.borrow().is_none());
        capture(&app, "art-keyboard.png");
        press(&app, "Search");
        let request = || jobs.borrow().clone().unwrap();
        assert!(matches!(request().request, ArtRequest::Search(query) if query == "moon, 2"));
        let reply = |data| {
            state
                .art
                .borrow_mut()
                .receive(&app, request().serial, Ok(data), now)
        };
        reply(ArtReply::Albums(vec![Album {
            id: "offer".into(),
            title: "Moon, Vol. 2".into(),
            artist: "Saturn".into(),
        }]));
        capture(&app, "art-search.png");
        press(&app, "Moon, Vol. 2 · Saturn");
        assert!(matches!(request().request, ArtRequest::Pin(id) if id == "offer"));
        reply(ArtReply::Pinned("saved".into()));
        assert!(matches!(request().request, ArtRequest::Slide {id,..} if id == "saved"));
        reply(slide("saved", false, false));
        state
            .art
            .borrow_mut()
            .sync(&app, &snapshot("playing", "a"), Duration::from_secs(600));
        assert!(art.get_active());
        assert_eq!(state.art.borrow().frame.current(), Some("saved"));
        assert!(crate::current_view(&app).art_visible);
        app.set_visible_view(false);
        assert!(!crate::current_view(&app).art_visible);
        app.set_visible_view(true);
        capture(&app, "art-pinned.png");
        tap(&app, LogicalPosition::new(400., 418.));
        assert!(!crate::current_view(&app).art_visible);
        assert!(!art.get_active());
        let commands = commands.borrow();
        assert_eq!(commands.len(), 0);
        assert!(jobs.borrow().is_none());
    }

    #[test]
    fn reconnect_with_same_generation_clears_only_the_reconnecting_notice() {
        let app = touchscreen();
        let (tx, _) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        let dashboard = app.global::<Dashboard>();
        let sync = || {
            controller
                .borrow_mut()
                .sync(&app, &snapshot("paused", "a"), Duration::ZERO)
        };
        sync();
        dashboard.invoke_navigate("art".into());
        controller.borrow_mut().offline(&app);
        assert_eq!(dashboard.get_notice(), "PeekBead is reconnecting.");
        sync();
        assert_eq!(dashboard.get_panel(), "art");
        assert_eq!(dashboard.get_notice(), "");
        controller.borrow_mut().offline(&app);
        dashboard.set_notice("Another error".into());
        sync();
        assert_eq!(dashboard.get_notice(), "Another error");
    }

    #[test]
    fn cancel_and_account_change_reject_late_load_and_results() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        app.show().unwrap();
        let now = Duration::ZERO;
        let sync = |id| {
            controller
                .borrow_mut()
                .sync(&app, &snapshot("paused", id), now)
        };
        sync("a");
        let dashboard = app.global::<Dashboard>();
        let art = app.global::<Art>();
        dashboard.invoke_navigate("art".into());
        art.invoke_request("display".into(), "old".into());
        let serial = jobs.borrow().as_ref().unwrap().serial;
        dashboard.invoke_navigate("".into());
        controller
            .borrow_mut()
            .receive(&app, serial, Ok(slide("old", false, false)), now);
        assert!(!controller.borrow().frame.active());
        dashboard.invoke_navigate("art-search".into());
        art.invoke_request("search".into(), "moon".into());
        let serial = jobs.borrow().as_ref().unwrap().serial;
        sync("b");
        controller.borrow_mut().receive(
            &app,
            serial,
            Ok(ArtReply::Albums(vec![Album {
                id: "old".into(),
                title: "Old".into(),
                artist: String::new(),
            }])),
            now,
        );
        assert_eq!(dashboard.get_panel(), "art");
        assert_eq!(art.get_albums().row_count(), 0);
        assert!(!art.get_active());
    }

    #[test]
    fn glance_suspension_expires_displayed_and_inflight_photos_without_monotonic_progress() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        let now = Duration::ZERO;
        let mut data = snapshot("paused", "a");
        data.at_a_glance = serde_json::from_value(json!({
            "slideshow":true,"source":"jellyfin","generation":"photos","libraryId":"album"
        }))
        .unwrap();
        controller.borrow_mut().sync(&app, &data, now);
        let receive = |reply| {
            let serial = jobs.borrow().as_ref().unwrap().serial;
            controller
                .borrow_mut()
                .receive(&app, serial, Ok(reply), now);
        };
        let view = app.global::<GlanceView>();
        for pending in [false, true] {
            controller.borrow_mut().wall_time = SystemTime::now;
            app.global::<Art>()
                .invoke_request("glance".into(), "".into());
            receive(ArtReply::Manifest(vec!["one".into()]));
            if !pending {
                receive(slide("one", false, false));
                assert!(view.get_compact());
                controller.borrow_mut().offline(&app);
            }
            controller.borrow_mut().wall_time = || SystemTime::now() + Duration::from_secs(600);
            if pending {
                receive(slide("one", false, false));
            } else {
                controller.borrow_mut().tick(&app, now);
            }
            assert!(!view.get_compact());
            assert_eq!(view.get_first().size().width, 0);
            assert_eq!(view.get_second().size().width, 0);
            assert!(jobs.borrow().is_none());
            app.global::<Art>().invoke_dismiss();
            controller.borrow_mut().sync(&app, &data, now);
        }
    }

    #[test]
    fn paused_automatic_fades_refreshes_offline_and_exits_on_play() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        app.show().unwrap();
        let art = app.global::<Art>();
        let sec = Duration::from_secs;
        let receive = |reply, time| {
            let serial = jobs.borrow().as_ref().unwrap().serial;
            controller
                .borrow_mut()
                .receive(&app, serial, Ok(reply), sec(time));
        };
        let sync = |state, time| {
            controller
                .borrow_mut()
                .sync(&app, &snapshot(state, "a"), sec(time))
        };
        let tick = |time| controller.borrow_mut().tick(&app, sec(time));
        sync("paused", 0);
        tick(299);
        assert!(jobs.borrow().is_none());
        tick(300);
        receive(ArtReply::Manifest(vec![]), 300);
        assert!(!art.get_active());
        tick(301);
        tick(601);
        receive(ArtReply::Manifest(vec!["one".into()]), 601);
        receive(slide("one", false, false), 601);
        tick(603);
        assert!(jobs.borrow().is_none());
        assert!(art.get_active());
        let sample = || app.window().take_snapshot().unwrap().as_bytes()[4 * (400 + 800 * 240)];
        let first = sample();
        tick(606);
        receive(ArtReply::Manifest(vec!["one".into()]), 606);
        assert!(jobs.borrow().is_none());
        assert_eq!(first, sample());
        let mut unavailable = snapshot("idle", "a");
        unavailable.status = "unavailable".into();
        controller.borrow_mut().sync(&app, &unavailable, sec(611));
        receive(ArtReply::Manifest(vec!["one".into(), "two".into()]), 611);
        receive(slide("two", false, true), 611);
        assert_eq!(first, sample());
        mock_elapsed_time(sec(1));
        let mid = sample();
        capture(&app, "art-transition.png");
        mock_elapsed_time(sec(1));
        let last = sample();
        assert!(first < mid && mid < last, "fade {first} {mid} {last}");
        assert_eq!(last, 255);
        tick(613);
        assert_eq!(art.get_first().cover.size().width, 0);
        receive(slide("one", true, false), 613);
        assert_eq!(sample(), last);
        tick(616);
        receive(ArtReply::Manifest(vec!["two".into()]), 616);
        assert_eq!(controller.borrow().frame.current(), Some("two"));
        assert_eq!(art.get_first().cover.size().width, 0);
        controller.borrow_mut().offline(&app);
        tick(620);
        assert!(art.get_active());
        assert!(jobs.borrow().is_none());
        sync("playing", 621);
        assert!(!art.get_active());
    }

    #[test]
    fn interaction_restarts_idle_and_cancels_in_flight_automatic_entry() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        app.show().unwrap();
        let sec = Duration::from_secs;
        let tick = |time| controller.borrow_mut().tick(&app, sec(time));
        controller
            .borrow_mut()
            .sync(&app, &snapshot("idle", "a"), sec(0));
        tick(299);
        let position = LogicalPosition::new(200., 200.);
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.,
            delta_y: 1.,
        });
        tick(300);
        assert!(jobs.borrow().is_none());
        tick(600);
        let serial = jobs.borrow().as_ref().unwrap().serial;
        tap(&app, position);
        controller.borrow_mut().receive(
            &app,
            serial,
            Ok(ArtReply::Manifest(vec!["late".into()])),
            sec(601),
        );
        assert!(!controller.borrow().frame.active());
        assert!(jobs.borrow().is_none());
    }

    #[test]
    fn only_known_idle_on_selected_jellyfin_screen_can_trigger_automatic() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        let dashboard = app.global::<Dashboard>();
        let sec = Duration::from_secs;
        let mut time = 0;
        let mut wait = |snapshot: Snapshot| {
            controller.borrow_mut().sync(&app, &snapshot, sec(time));
            time += 300;
            controller.borrow_mut().tick(&app, sec(time));
            assert!(jobs.borrow().is_none());
        };
        for state in ["stale", "playing", "offline", "ambiguous"] {
            wait(snapshot(state, "a"));
        }
        let idle = || snapshot("idle", "a");
        let mut unavailable = idle();
        unavailable.status = "unavailable".into();
        wait(unavailable);
        let mut paused = idle();
        paused.updates_paused = true;
        wait(paused);
        let mut missing = idle();
        missing.selected = None;
        wait(missing);
        let mut disabled = idle();
        disabled.art_mode.automatic = false;
        wait(disabled);
        dashboard.set_screen("services".into());
        wait(idle());
        dashboard.set_screen("jellyfin".into());
        dashboard.set_panel("settings".into());
        wait(idle());
        dashboard.set_panel("".into());
        dashboard.set_setup_state("waiting".into());
        wait(idle());
        dashboard.set_setup_state("".into());
        controller.borrow_mut().sync(&app, &idle(), sec(time));
        controller.borrow_mut().tick(&app, sec(time + 300));
        let serial = jobs.borrow().as_ref().unwrap().serial;
        let mut replacement = idle();
        replacement.selected = Some("other".into());
        replacement.devices[0].id = "other".into();
        controller
            .borrow_mut()
            .sync(&app, &replacement, sec(time + 301));
        controller.borrow_mut().receive(
            &app,
            serial,
            Ok(ArtReply::Manifest(vec!["late".into()])),
            sec(time + 302),
        );
        assert!(jobs.borrow().is_none());
        assert!(!controller.borrow().frame.active());
    }

    #[test]
    fn library_switches_survive_delayed_and_coalesced_snapshots() {
        let app = touchscreen();
        let (tx, _) = watch::channel(None);
        let _state = crate::DisplayState::new(&app, tx);
        let dashboard = app.global::<Dashboard>();
        let settings = app.global::<crate::TouchSettings>();
        let queued = Rc::new(RefCell::new(None));
        let log = queued.clone();
        let weak = app.as_weak();
        dashboard.on_send(move |action, a, b, c| {
            *log.borrow_mut() = dashboard::command(&action, &a, &b, &c);
            weak.unwrap().global::<Dashboard>().set_sending(true);
        });
        let sync = |generation: &str, revision: i32, automatic: bool, playing: bool| {
            let mut snapshot = snapshot("paused", generation);
            snapshot.art_library = serde_json::from_value(json!({"switchRevision":revision,"automatic":automatic,"collectPlaying":playing,
                "count":0,"bytes":0,"limitBytes":2000000000,"lastSync":null,"state":"idle","processed":0,"total":0,"failed":0})).unwrap();
            dashboard::sync(&app, &snapshot);
        };
        let submit = |label, revision: i32, playing: bool| {
            press(&app, label);
            let command = queued.borrow_mut().take().unwrap();
            let payload = command.payload.clone();
            dashboard::command_finished(
                &app,
                command,
                Ok(
                    json!({"ok":true,"switchRevision":revision,"automatic":false,"collectPlaying":playing}),
                ),
            );
            payload
        };
        sync("alpha", 0, true, true);
        app.show().unwrap();
        dashboard.invoke_navigate("library".into());
        submit("Automatic sync: On", 1, true);
        sync("alpha", 0, true, true);
        mock_elapsed_time(Duration::from_secs(5));
        assert!(!settings.get_automatic());
        assert_eq!(
            submit("Now Playing: On", 2, false),
            json!({"action":"setSwitch","generation":"alpha","name":"collectPlaying","enabled":false})
        );
        sync("alpha", 1, false, true);
        mock_elapsed_time(Duration::from_secs(5));
        assert!(!settings.get_collect_playing());
        assert!(!settings.get_automatic());
        sync("alpha", 3, true, true);
        assert!(settings.get_collect_playing());
        assert!(settings.get_automatic());
        press(&app, "Automatic sync: On");
        sync("alpha", 5, true, false);
        let delayed = queued.borrow_mut().take().unwrap();
        dashboard::command_finished(
            &app,
            delayed,
            Ok(json!({"ok":true,"switchRevision":4,"automatic":false,"collectPlaying":true})),
        );
        assert!(settings.get_automatic());
        assert!(!settings.get_collect_playing());
        press(&app, "Automatic sync: On");
        sync("other", 0, true, true);
        let stale = queued.borrow_mut().take().unwrap();
        dashboard::command_finished(
            &app,
            stale,
            Ok(json!({"ok":true,"switchRevision":4,"automatic":false,"collectPlaying":true})),
        );
        assert!(settings.get_automatic());
        press(&app, "Now Playing: On");
        let failed = queued.borrow_mut().take().unwrap();
        assert_eq!(failed.payload["generation"], "other");
        dashboard::command_finished(&app, failed, Err("Save failed".into()));
        assert!(settings.get_collect_playing());
    }

    #[test]
    fn library_display_settings_touch_and_snapshot_drafts_at_800_by_480() {
        let app = touchscreen();
        let (tx, _) = watch::channel(None);
        let _state = crate::DisplayState::new(&app, tx);
        let dashboard = app.global::<Dashboard>();
        let commands = Rc::new(RefCell::new(Vec::new()));
        let log = commands.clone();
        dashboard.on_send(move |action, a, b, c| {
            log.borrow_mut()
                .push(dashboard::command(&action, &a, &b, &c).unwrap());
        });
        let mut data = json!({"status":"ready", "artMode":{"available":true,"generation":"alpha","intervalSeconds":180},
            "artLibrary":{"automatic":true,"collectPlaying":true,"count":12,"bytes":32000000,"limitBytes":2000000000,
                "lastSync":1750000000,"state":"partial","processed":14,"total":20,"failed":2},"brightness":null});
        let sync = |data: &serde_json::Value| {
            dashboard::sync(&app, &serde_json::from_value(data.clone()).unwrap())
        };
        sync(&data);
        app.show().unwrap();
        press(&app, "Display menu");
        press(&app, "Settings");
        assert!(
            i_slint_backend_testing::ElementHandle::find_by_accessible_label(&app, "Display")
                .next()
                .is_none()
        );
        data["brightness"] = json!({"normal":40,"artEnabled":false,"art":50,"nightEnabled":false,"night":15,
            "start":"22:00","end":"07:00","effective":40,"error":null});
        sync(&data);
        press(&app, "Artwork Library");
        capture(&app, "library.png");
        press(&app, "Automatic sync: On");
        assert_eq!(
            commands.borrow_mut().pop().unwrap().payload,
            json!({"action":"setSwitch","generation":"alpha","name":"automatic","enabled":false})
        );
        press(&app, "Sync now");
        assert_eq!(
            commands.borrow_mut().pop().unwrap().payload,
            json!({"action":"sync","generation":"alpha"})
        );
        press(&app, "Clear cache");
        assert!(commands.borrow().is_empty());
        capture(&app, "confirm.png");
        data["artMode"]["generation"] = json!("next");
        sync(&data);
        press(&app, "Clear cache");
        press(&app, "Confirm clear");
        let clear = commands.borrow_mut().pop().unwrap();
        assert_eq!(clear.endpoint, "art-library");
        assert_eq!(clear.payload, json!({"action":"clear","generation":"next"}));
        press(&app, "Back");
        press(&app, "Display");
        capture(&app, "display.png");
        let normal = i_slint_backend_testing::ElementHandle::find_by_accessible_label(
            &app,
            "Normal brightness",
        )
        .next()
        .unwrap();
        let at = normal.absolute_position();
        tap(
            &app,
            LogicalPosition::new(
                at.x + normal.size().width * 0.8,
                at.y + normal.size().height / 2.,
            ),
        );
        assert!(app.global::<crate::TouchSettings>().get_draft().normal > 70);
        press(&app, "25%");
        assert_eq!(normal.accessible_value().unwrap(), "25");
        let command = crate::touch_settings::take_brightness(&app).unwrap();
        assert_eq!(command.endpoint, "brightness");
        assert_eq!(command.payload, json!({"normal":25}));
        press(&app, "Start hour +");
        press(&app, "End minute −");
        press(&app, "Art Mode: Off");
        press(&app, "Night cap: Off");
        data["brightness"]["art"] = json!(80);
        sync(&data);
        capture(&app, "display-edits.png");
        assert_eq!(
            crate::touch_settings::take_brightness(&app)
                .unwrap()
                .payload,
            json!({"artEnabled":true,"nightEnabled":true,"start":"23:00","end":"07:59"})
        );
        assert_eq!(app.global::<Art>().get_interval(), 180);
        data["brightness"]["start"] = json!("06:00");
        sync(&data);
        press(&app, "Start hour +");
        sync(&data);
        assert!(crate::touch_settings::take_brightness(&app).is_none());
        press(&app, "Start minute +");
        let attempt = crate::touch_settings::take_brightness(&app).unwrap();
        assert_eq!(attempt.payload["start"], "07:01");
        dashboard::command_finished(&app, attempt, Err("Save failed".into()));
        let settings = app.global::<crate::TouchSettings>();
        assert_eq!(settings.get_draft(), settings.get_saved());
        assert_eq!(dashboard.get_notice(), "Save failed");
    }

    #[test]
    fn settings_grid_physical_input_and_escape_return_to_services() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let mut state = crate::DisplayState::new(&app, tx);
        let now = Duration::ZERO;
        state.apply(
            &app,
            crate::Update::Snapshot(Box::new(snapshot("paused", "a")), Instant::now()),
            now,
        );
        app.show().unwrap();
        let dashboard = app.global::<Dashboard>();
        let art = app.global::<Art>();
        let saved = Rc::new(RefCell::new(None));
        let copy = saved.clone();
        dashboard.on_send(move |action, a, b, c| {
            *copy.borrow_mut() = dashboard::command(&action, &a, &b, &c)
        });
        for label in ["Display menu", "Settings", "Idle & Art Mode"] {
            press(&app, label);
        }
        capture(&app, "art-settings.png");
        press(&app, "+");
        press(&app, "Save");
        let command = saved.borrow_mut().take().unwrap();
        assert_eq!(command.endpoint, "art-mode");
        assert_eq!(
            command.payload,
            json!({"idleMode":"art","intervalSeconds":6,"maxAgeDays":73})
        );
        press(&app, "Close");
        dashboard.set_screen("services".into());
        for label in [
            "Display menu",
            "Modules",
            "Art Mode",
            "Choose an album",
            "Search Jellyfin",
        ] {
            press(&app, label);
        }
        key(&app, "x");
        key(&app, Key::Return);
        assert!(
            matches!(&jobs.borrow().as_ref().unwrap().request, ArtRequest::Search(q) if q == "x")
        );
        press(&app, "Back");
        let receive = |reply| {
            let serial = jobs.borrow().as_ref().unwrap().serial;
            state.art.borrow_mut().receive(&app, serial, Ok(reply), now);
        };
        receive(ArtReply::Manifest(
            (0..18).map(|n| format!("id{n}")).collect(),
        ));
        let thumb = image::load_from_memory(include_bytes!("../../web/demo-cover.webp"))
            .unwrap()
            .thumbnail(160, 160)
            .into_rgba8();
        receive(ArtReply::Thumbnails(vec![Some(thumb.clone()); 15]));
        capture(&app, "art-grid.png");
        press(&app, "Next");
        receive(ArtReply::Thumbnails(vec![Some(thumb); 3]));
        press(&app, "Saved cover 16");
        assert!(
            matches!(&jobs.borrow().as_ref().unwrap().request,ArtRequest::Slide{id,..} if id == "id15")
        );
        receive(slide("id15", false, false));
        assert!(art.get_active());
        app.window().set_fullscreen(true);
        key(&app, Key::Escape);
        assert!(!art.get_active());
        assert!(app.window().is_fullscreen());
        assert_eq!(dashboard.get_screen(), "services");
    }

    #[test]
    fn missing_unreadable_denied_and_expired_covers() {
        let app = touchscreen();
        let (tx, jobs) = watch::channel(None);
        let controller = Controller::install(&app, tx);
        let art = app.global::<Art>();
        let dashboard = app.global::<Dashboard>();
        let sec = Duration::from_secs;
        let receive = |reply, time| {
            let serial = jobs.borrow().as_ref().unwrap().serial;
            controller
                .borrow_mut()
                .receive(&app, serial, reply, sec(time));
        };
        controller
            .borrow_mut()
            .sync(&app, &snapshot("paused", "a"), sec(0));
        dashboard.invoke_navigate("art".into());
        art.invoke_request("slideshow".into(), "".into());
        receive(Ok(ArtReply::Manifest(vec!["broken".into()])), 0);
        receive(
            Ok(ArtReply::Slide {
                id: "broken".into(),
                preload: false,
                pixels: None,
            }),
            0,
        );
        assert_eq!(dashboard.get_notice(), EMPTY);
        art.invoke_request("slideshow".into(), "".into());
        receive(Ok(ArtReply::Manifest(vec!["one".into()])), 0);
        receive(Ok(slide("one", false, false)), 0);
        controller.borrow_mut().tick(&app, sec(5));
        receive(Ok(ArtReply::Manifest(vec![])), 5);
        assert!(!art.get_active());
        dashboard.invoke_navigate("art".into());
        art.invoke_request("pin".into(), "current".into());
        receive(Ok(ArtReply::Pinned("selected".into())), 6);
        receive(Ok(slide("selected", false, false)), 6);
        controller.borrow_mut().tick(&app, sec(600));
        assert!(art.get_active());
        assert!(jobs.borrow().is_none());
        controller
            .borrow_mut()
            .sync(&app, &snapshot("paused", "b"), sec(601));
        assert!(!art.get_active());
        assert_eq!(art.get_first().cover.size().width, 0);
        dashboard.invoke_navigate("art".into());
        art.invoke_request("slideshow".into(), "".into());
        receive(Ok(ArtReply::Manifest(vec!["b".into()])), 602);
        receive(Ok(slide("b", false, false)), 602);
        controller.borrow_mut().tick(&app, sec(607));
        receive(Err(ArtError::Failed("Storage unavailable".into())), 607);
        assert!(art.get_active());
        assert_eq!(controller.borrow().frame.current(), Some("b"));
        controller.borrow_mut().tick(&app, sec(612));
        receive(Err(ArtError::Denied), 612);
        assert!(!art.get_active());
    }
}
