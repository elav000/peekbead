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
struct Switches {
    automatic: bool,
    collect_playing: bool,
    #[serde(default)]
    switch_revision: i32,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Library {
    #[serde(flatten)]
    switches: Switches,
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

// Socket and HTTP can deliver the same generation's commits in either order.
fn accept_switches(ui: &TouchSettings<'_>, switches: &Switches) {
    if switches.switch_revision >= ui.get_switch_revision() {
        ui.set_switch_revision(switches.switch_revision);
        ui.set_automatic(switches.automatic);
        ui.set_collect_playing(switches.collect_playing);
    }
}

pub fn configured(window: &NowPlaying, command: &Command, response: &serde_json::Value) {
    let ui = window.global::<TouchSettings>();
    if command.payload["generation"] == ui.get_generation().as_str()
        && let Ok(switches) = serde_json::from_value(response.clone())
    {
        accept_switches(&ui, &switches);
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
        ui.set_switch_revision(0);
        ui.set_generation(generation.into());
    }
    let library = &snapshot.art_library;
    accept_switches(&ui, &library.switches);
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
        ui.set_edits(Default::default());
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
    // Only touches since the previous send belong to this command. The saved
    // snapshot may be older or newer than the draft on unrelated fields.
    let edits = ui.get_edits();
    ui.set_edits(Default::default());
    let time = |minutes: i32| format!("{:02}:{:02}", minutes / 60, minutes % 60);
    let mut payload = json!({});
    if edits.normal {
        payload["normal"] = json!(levels.normal);
    }
    if edits.art_enabled {
        payload["artEnabled"] = json!(levels.art_enabled);
    }
    if edits.art {
        payload["art"] = json!(levels.art);
    }
    if edits.night_enabled {
        payload["nightEnabled"] = json!(levels.night_enabled);
    }
    if edits.night {
        payload["night"] = json!(levels.night);
    }
    if edits.start {
        payload["start"] = json!(time(levels.start));
    }
    if edits.end {
        payload["end"] = json!(time(levels.end));
    }
    Some(Command {
        endpoint: "brightness",
        payload,
    })
}

pub fn flush(window: &NowPlaying, commands: &tokio::sync::mpsc::Sender<Command>) {
    let edits = window.global::<TouchSettings>().get_edits();
    if let Some(command) = take_brightness(window) {
        let dashboard = window.global::<Dashboard>();
        if commands.try_send(command).is_ok() {
            dashboard.set_sending(true);
            dashboard.set_notice("".into());
        } else {
            window.global::<TouchSettings>().set_edits(edits);
        }
    }
}
