use std::{collections::HashSet, time::Duration};

use serde::Deserialize;

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub automatic: bool,
    pub idle_mode: String,
    pub interval_seconds: u64,
    pub max_age_days: i32,
    pub available: bool,
    pub generation: String,
}

impl Settings {
    pub fn destination(&self) -> &str {
        match self.idle_mode.as_str() {
            "glance" => "glance",
            "art" => "art",
            "" if self.automatic => "art",
            _ => "off",
        }
    }
}

#[derive(Default, PartialEq)]
enum Mode {
    #[default]
    Off,
    Automatic,
    Manual,
    Pinned,
}

#[derive(Default)]
pub struct Frame {
    mode: Mode,
    idle_since: Option<Duration>,
    current: Option<String>,
    seen: HashSet<String>,
    pub broken: HashSet<String>,
    pub preloaded: Option<String>,
    pub shown_at: Duration,
    pub needs_preload: bool,
}

impl Frame {
    pub fn tick(&mut self, now: Duration, eligible: bool, playing: bool) {
        if playing || !eligible {
            self.activity();
            if self.automatic() && (playing || !self.active()) {
                self.exit();
            }
        } else if self.mode == Mode::Off
            && now.saturating_sub(*self.idle_since.get_or_insert(now)) >= Duration::from_secs(300)
        {
            self.mode = Mode::Automatic;
        }
    }

    pub fn activity(&mut self) {
        self.idle_since = None;
    }

    pub fn enter_manual(&mut self) {
        self.exit();
        self.mode = Mode::Manual;
    }

    pub fn enter_pinned(&mut self) {
        self.exit();
        self.mode = Mode::Pinned;
    }

    pub fn clear_slides(&mut self, now: Duration) {
        *self = Self {
            mode: std::mem::take(&mut self.mode),
            shown_at: now,
            ..Self::default()
        };
    }

    pub fn exit(&mut self) {
        *self = Self::default();
    }

    pub fn automatic(&self) -> bool {
        self.mode == Mode::Automatic
    }

    pub fn pinned(&self) -> bool {
        self.mode == Mode::Pinned
    }

    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    pub fn active(&self) -> bool {
        self.current().is_some()
    }

    pub fn show(&mut self, id: String, now: Duration) {
        // A preload can cross the cycle boundary before the next manifest arrives.
        // Commit the new shuffle only when that slide actually becomes visible.
        if self.seen.contains(&id) {
            self.seen.clear();
        }
        self.seen.insert(id.clone());
        self.current = Some(id);
        self.shown_at = now;
        self.needs_preload = !self.pinned();
    }

    pub fn refresh(&mut self, ids: &[String]) {
        let present: HashSet<_> = ids.iter().collect();
        self.seen.retain(|id| present.contains(id));
        self.broken.retain(|id| present.contains(id));
        if self
            .preloaded
            .as_ref()
            .is_some_and(|id| !present.contains(id))
        {
            self.preloaded = None;
        }
    }

    pub fn exhausted(&self, ids: &[String]) -> bool {
        ids.iter()
            .all(|id| self.seen.contains(id) || self.broken.contains(id))
    }

    pub fn next(&self, ids: &[String]) -> Option<String> {
        let mut choices: Vec<_> = ids
            .iter()
            .filter(|id| !self.broken.contains(*id) && self.current.as_ref() != Some(*id))
            .collect();
        if choices.is_empty() {
            return None;
        }
        if choices.iter().any(|id| !self.seen.contains(*id)) {
            choices.retain(|id| !self.seen.contains(*id));
        }
        Some(choices[fastrand::usize(..choices.len())].clone())
    }
}

#[cfg(test)]
mod art_mode_native {
    use super::*;

    #[test]
    fn five_continuous_minutes_activity_playback_and_exit() {
        let mut frame = Frame::default();
        let ms = Duration::from_millis;
        frame.tick(ms(0), true, false);
        frame.tick(ms(299999), true, false);
        assert!(!frame.automatic());
        frame.activity();
        frame.tick(ms(300000), true, false);
        assert!(!frame.automatic());
        frame.tick(ms(600000), true, false);
        assert!(frame.automatic());
        frame.tick(ms(600001), true, true);
        assert!(!frame.automatic());
        frame.tick(ms(600002), true, false);
        frame.tick(ms(900001), false, false);
        frame.tick(ms(900002), true, false);
        assert!(!frame.automatic());
        frame.tick(ms(1200002), true, false);
        assert!(frame.automatic());
        frame.exit();
        frame.tick(ms(1200003), true, false);
        assert!(!frame.automatic());
        frame.enter_manual();
        frame.show("a".into(), ms(0));
        frame.tick(ms(1200004), false, true);
        assert!(frame.active());
    }

    #[test]
    fn shuffle_distinct_between_cycles_and_skip_broken() {
        let ids = ["a", "b", "c"].map(String::from);
        let mut frame = Frame::default();
        frame.enter_manual();
        let mut last = String::new();
        for _ in 0..20 {
            let first = frame.next(&ids).unwrap();
            assert_ne!(last, first);
            let mut seen = HashSet::new();
            frame.show(first.clone(), Duration::ZERO);
            seen.insert(first);
            for _ in 0..2 {
                last = frame.next(&ids).unwrap();
                assert!(seen.insert(last.clone()));
                frame.show(last.clone(), Duration::ZERO);
            }
        }
        assert_eq!(frame.next(&[]), None);
        assert_eq!(frame.next(std::slice::from_ref(&last)), None);
        frame.broken.insert("bad".into());
        assert_eq!(frame.next(&["bad".into(), last]), None);
    }

    #[test]
    fn pinned_stays_after_play_and_tick() {
        let mut frame = Frame::default();
        let selected_id = "saved";
        frame.enter_pinned();
        frame.show(selected_id.into(), Duration::ZERO);
        frame.tick(Duration::from_secs(600), true, true);
        assert_eq!(frame.current(), Some(selected_id));
        assert!(frame.pinned());
        frame.exit();
        assert!(!frame.active());
    }
}
