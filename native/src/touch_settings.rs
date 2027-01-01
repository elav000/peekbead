use chrono::{DateTime, Local, NaiveTime, Timelike};
use serde::Deserialize;
use serde_json::json;
use slint::ComponentHandle;

use crate::{
    Dashboard, Levels, NowPlaying, TouchSettings,
    backend::{Command, Snapshot},
};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Library {
    automatic: bool,
    collect_playing: bool,
    count: u64,
    bytes: u64,
    limit_bytes: u64,
    last_sync: Option<i64>,
    state: String,
    processed: u64,
    total: u64,
    failed: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Brightness {
    normal: i32,
    art_enabled: bool,
    art: i32,
    night_enabled: bool,
    night: i32,
    start: String,
    end: String,
    effective: i32,
    error: Option<String>,
}

fn minute(value: &str) -> Option<i32> {
    let time = NaiveTime::parse_from_str(value, "%H:%M").ok()?;
    Some((time.hour() * 60 + time.minute()) as i32)
}

impl Brightness {
    fn levels(&self) -> Option<Levels> {
        Some(Levels {
            normal: self.normal,
            art_enabled: self.art_enabled,
            art: self.art,
            night_enabled: self.night_enabled,
            night: self.night,
            start: minute(&self.start)?,
            end: minute(&self.end)?,
        })
    }
}

fn accept_switches(ui: &TouchSettings<'_>) {
    ui.set_awaiting_switches(false);
    ui.set_automatic(ui.get_observed_automatic());
    ui.set_collect_playing(ui.get_observed_playing());
}

pub fn configured(window: &NowPlaying, command: &Command) {
    let ui = window.global::<TouchSettings>();
    let payload = &command.payload;
    if payload["generation"] != ui.get_generation().as_str() {
        return;
    }
    let automatic = payload["automatic"] == true;
    let playing = payload["collectPlaying"] == true;
    let acknowledged =
        (automatic, playing) == (ui.get_observed_automatic(), ui.get_observed_playing());
    // The next tap replaces both switches, even when HTTP completes before the socket update.
    ui.set_observed_automatic(automatic);
    ui.set_observed_playing(playing);
    accept_switches(&ui);
    if !acknowledged {
        ui.set_awaiting_switches(true);
        let serial = ui.get_switch_serial().wrapping_add(1);
        ui.set_switch_serial(serial);
        let weak = window.as_weak();
        // A concurrent write can coalesce away the matching snapshot. Follow the latest pair then.
        slint::Timer::single_shot(std::time::Duration::from_secs(4), move || {
            let Some(window) = weak.upgrade() else { return };
            let ui = window.global::<TouchSettings>();
            if ui.get_awaiting_switches() && ui.get_switch_serial() == serial {
                accept_switches(&ui);
            }
        });
    }
}

pub fn sync(window: &NowPlaying, snapshot: &Snapshot) {
    let ui = window.global::<TouchSettings>();
    let mode = &snapshot.art_mode;
    let generation = if mode.available {
        mode.generation.as_str()
    } else {
        ""
    };
    if ui.get_generation() != generation {
        ui.set_confirming(false);
        ui.set_awaiting_switches(false);
        ui.set_generation(generation.into());
    }
    let library = &snapshot.art_library;
    ui.set_observed_automatic(library.automatic);
    ui.set_observed_playing(library.collect_playing);
    if !ui.get_awaiting_switches()
        || (ui.get_automatic(), ui.get_collect_playing())
            == (library.automatic, library.collect_playing)
    {
        accept_switches(&ui);
    }
    ui.set_storage(
        format!(
            "{} covers · {:.2} MB / {} GB",
            library.count,
            library.bytes as f64 / 1e6,
            library.limit_bytes / 1_000_000_000
        )
        .into(),
    );
    let date = library
        .last_sync
        .and_then(|t| DateTime::from_timestamp(t, 0))
        .map(|date| {
            date.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "Never".into());
    ui.set_last_sync(date.into());
    let state = match library.state.as_str() {
        "syncing" => "Syncing",
        "partial" => "Partial sync",
        "full" => "Storage full",
        "error" => "Sync error",
        _ => "Idle",
    };
    ui.set_syncing(library.state == "syncing");
    ui.set_progress(
        format!(
            "{state} · {} / {} albums · {} skipped or failed",
            library.processed, library.total, library.failed
        )
        .into(),
    );

    if let Some(brightness) = &snapshot.brightness
        && let Some(levels) = brightness.levels()
    {
        ui.set_effective(brightness.effective);
        ui.set_error(brightness.error.as_deref().unwrap_or_default().into());
        if !ui.get_supported() || (!ui.get_dirty() && !window.global::<Dashboard>().get_sending()) {
            ui.set_draft(levels.clone());
        }
        ui.set_saved(levels);
        ui.set_supported(true);
    } else {
        ui.set_supported(false);
        ui.set_dirty(false);
    }
}

// The display tick drains only the latest drag value after the previous save finishes.
pub fn take_brightness(window: &NowPlaying) -> Option<Command> {
    let ui = window.global::<TouchSettings>();
    if !ui.get_dirty() || window.global::<Dashboard>().get_sending() {
        return None;
    }
    let levels = ui.get_draft();
    if levels.start == levels.end {
        return None;
    }
    ui.set_dirty(false);
    let time = |minutes: i32| format!("{:02}:{:02}", minutes / 60, minutes % 60);
    Some(Command {
        endpoint: "brightness",
        payload: json!({"normal":levels.normal, "artEnabled":levels.art_enabled, "art":levels.art,
            "nightEnabled":levels.night_enabled, "night":levels.night, "start":time(levels.start), "end":time(levels.end)}),
    })
}

pub fn flush(window: &NowPlaying, commands: &tokio::sync::mpsc::Sender<Command>) {
    if let Some(command) = take_brightness(window) {
        let dashboard = window.global::<Dashboard>();
        if commands.try_send(command).is_ok() {
            dashboard.set_sending(true);
            dashboard.set_notice("".into());
        } else {
            window.global::<TouchSettings>().set_dirty(true);
        }
    }
}
