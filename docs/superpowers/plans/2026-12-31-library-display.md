# Artwork Library and Display Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fill the slideshow from Jellyfin and control the Pi touchscreen’s real brightness.

**Architecture:** The shared Rust service owns the archive, one background sync worker and one backlight controller. Native and browser clients share preferences and report frame visibility independently.

**Tech Stack:** Rust, Tokio, Axum, chrono, Slint, browser JS/CSS, Node tests.

**Spec:** [Library and display design](../specs/2026-12-31-library-display-design.md)

## Global Constraints

- Both clients at 800 × 480; no chrome on art, no playback commands. Preserve the existing 180-second user setting.
- 2,000,000,000 bytes; full initial sync then every 24 hours; 90 days default retention for nonmembers.
- Connection-scoped data; no old-generation writes. No elevated privileges. Hardware brightness 5–100%.

## Review Focus

- Paused first observation must populate once without renewing last play.
- A failed or partial page must not expire existing library members.
- Clearing or replacing the archive during a download must discard that result.
- A disconnected frame cannot strand the panel at Art brightness.
- Crossing midnight or losing hardware access must not black out the display.

---

### Task 1: Archive and selected album collection

**Files:** `server/src/{art_cache,art_mode,playback,jellyfin_screen}.rs`, `server/tests/display.rs`.

**Interfaces:** Add `ArtCache::stats(&self) -> (usize,u64)`, batch import and `reconcile(&mut self, members: &HashSet<String>, now: u64) -> io::Result<()>` keyed by existing album identity. Keep old index readable with serde defaults.

- [ ] Add `library_cache` tests: `assert_eq!(paused_ids.len(), 1)` on paused first sight, unchanged timestamp after repeat and restart; assert active members survive day 91, removed expire exactly 90 days after first confirmed absence, cap blocks bulk churn and foreground selection wins. Confirm `cargo test -p peekbead library_cache` fails.
- [ ] Implement distinct membership/removal and playback dates, bounded atomic batch index saves, priority eviction, missing paused artwork collection and cached manifest reuse with file-loss detection. Keep generation and revision ordering protections.
- [ ] Run `cargo test --locked -p peekbead` including existing denial/race tests. Require green. Commit `git add server && git commit -m 'Retain library artwork and collect paused covers without renewing play age'`.

### Task 2: Incremental Jellyfin worker and controls

**Files:** Create `server/src/art_library.rs`; modify `server/src/{lib,art_mode,art_cache,jellyfin,jellyfin_screen}.rs`, `server/tests/display.rs`.

**Interfaces:** Snapshot `artLibrary:{automatic,collectPlaying,count,bytes,limitBytes,lastSync,state,processed,total,failed}`; lastSync nullable Unix seconds, state `idle|syncing|full|error|partial`. POST `/api/art-library` with generation plus action `sync`, `clear`, or `configure` with both booleans. `async fn run(app: App)` in service task set.

- [ ] Add `art_library` mock tests: two pages including duplicates, `assert_eq!(second_run_image_requests, 0)`, changed tag fetches once, partial failure does not reconcile, interrupted restart resumes, 401 denies, delayed image after clear or replacement is discarded, toggles survive restart, foreground work wins. Run `cargo test -p peekbead art_library` and verify red.
- [ ] Use user-scoped MusicAlbum pages of 100, advance by raw items, guard against repeated pages. Serialize scans, yield between downloads, check generation and cancellation before commits, bound retries and surface failures. Reserve 512 MiB free space. Preserve pin and Now Playing priority. Clear only artwork, pause both switches. Migrate test fixtures to explicitly control auto sync.
- [ ] Run `cargo test --locked -p peekbead` and strict clippy. Commit `git add server && git commit -m 'Sync authorized Jellyfin album artwork incrementally'`.

### Task 3: Hardware brightness and frame ownership

**Files:** Create `server/src/brightness.rs`; modify `server/src/lib.rs`, `server/tests/display.rs`.

**Interfaces:** Snapshot `brightness:null|{normal,artEnabled,art,nightEnabled,night,start,end,effective,error}`; POST `/api/brightness` accepts the seven preference fields, hours as HH:MM. Optional `artVisible` boolean on existing socket screen message. `effective(prefs: &Preferences, art: bool, minute: u16) -> u8`.

- [ ] Fake-device tests: `assert_eq!(raw(5,255),13)`, day/night boundary and midnight, never brighten at night, invalid values rejected, last visible socket disconnect restores brightness, missing/unwritable hardware, persisted restart and bounded writes. Run `cargo test -p peekbead brightness` and verify red.
- [ ] Discover trusted Linux backlight only, use fake sysfs root injected only in tests. Persist validated settings, coalesce slider writes, schedule via chrono local clock, release viewer state on disconnect. No hardware writes in demo or tests against host.
- [ ] Run `cargo test --locked -p peekbead` and strict clippy. Commit `git add server && git commit -m 'Manage shared hardware brightness by frame visibility and local time'`.

### Task 4: Touch settings in both clients and verification

**Files:** `web/{display.js,index.html,display.css,art-mode.js}`, `tests/art-mode.test.mjs`, `native/src/{backend,dashboard,main,art_picker}.rs`, `native/ui/{panels,now-playing,art-picker}.slint`, `README.md`. Split dedicated settings modules as needed, register web assets in `server/src/lib.rs`.

**Interfaces:** Consume Tasks 2–3 snapshots, commands and socket message. Report actual visibility including pinned frames on transition and reconnect, without changing the underlying screen subscription.

- [ ] Test both clients with fixture snapshots and simulated input: `assert.equal(clearRequestsBeforeConfirmation,0)`, unsupported hardware hidden, preset and time fields round-trip, reconnect reports visible, exit reports false. Run `node --test tests/*.mjs` and `cargo test -p peekbead-slint`, verify new tests red.
- [ ] Implement Artwork Library status, progress, toggles, Sync now and confirmed Clear cache. Implement Display sliders, presets, Art override and touch-friendly schedule controls. Prevent incoming snapshots overwriting drafts. Document settings, disk cap, permissions and troubleshooting.
- [ ] Verify both at 800 × 480 against mock Jellyfin and fake hardware. Run `cargo fmt --all -- --check && cargo clippy --locked --workspace --all-targets -- -D warnings && cargo test --locked --workspace --all-targets && node --test tests/*.mjs`. Require green before `git add server/src/lib.rs native web tests README.md && git commit -m 'Expose artwork library and display settings on both touch interfaces'`.
- [ ] After deployment approval verify exact revision on Pi, observe real sync counts, verify reversible brightness change and restore original value. Report any outstanding physical checks.
