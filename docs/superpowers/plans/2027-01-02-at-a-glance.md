# At a Glance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver the approved idle dashboard with optional slides in both displays.

**Architecture:** Rust owns persisted options, weather and private photo access. Each client shares rotation with Art Mode but renders dashboard visibility independently. Changes reach both clients through existing snapshots.

**Tech Stack:** Rust, Tokio/Axum, image, Slint, browser JS, Node tests.

**Spec:** docs/superpowers/specs/2027-01-02-at-a-glance-design.md

## Global Constraints

800 × 480, five uninterrupted minutes, two-second fades, one preload, no playback commands. Preserve old settings and fullscreen behavior. No user data in tests. Scope commits by path.

## Review Focus

- Old automatic=true survives migration and unrelated saves.
- Midnight or AQI outage must not erase the forecast.
- Revocation during preload or single-photo hold clears private frames.
- Empty folders and broken media leave clock and weather usable.
- Playback and late responses must not reopen dismissed automatic views.

## Shared interfaces

Snapshot `artMode.idleMode`: `off|art|glance`; legacy `automatic` derived true only for art. Existing `art-mode` command accepts idleMode alongside intervalSeconds/maxAgeDays and legacy automatic. Snapshot `atAGlance`: `{slideshow:boolean,source:'local'|'covers'|'jellyfin',secondHand:boolean,libraryId:string,generation:string,folder:string}`. Command `at-a-glance` accepts those four writable fields plus generation as stale-write guard. `GET /api/photos/libraries?generation=…` returns `[{id,name}]`; `/api/photos?generation=…` returns string ID array; `/api/photos/{id}?generation=…` returns fitted image; append `&validate=1` for access check (204). Skip 422 corrupt media; immediately clear both layers on 401/403/404/409 (denied, removed, stale). For transport errors or 5xx, do not present unverified preloads. Enforce an independent hard five-minute access deadline from the last successful authorization for displayed Jellyfin photos, even with one photo, hung validation or service outage. Begin revalidation early. Rotate photo generation for source, layout, library, account or server changes; forget library on identity change, reject stale writes and late responses. A second-hand change does not rotate generation. Explicit idleMode wins; legacy false preserves an existing glance choice when saving unrelated settings, otherwise map legacy true/false to art/off. Use photo generation for these; cover generation remains separate. Player `glance.observation` stays compatible. Dashboard uses `glance.details` (null if no readings), with nullable integers `temperature,code,high,low,feelsLike,wind,precip,precipHours,aqi`, nullable boolean `day`, `stale:boolean` for forecast only and `aqiStale:boolean`; clients derive condition and US category. New web modules registered in server/src/lib.rs at integration.

### Task 1: Weather (server/src/glance.rs)
- [ ] Test `assert_eq!(observation["precipHours"], 1)` on equal chances across midnight, partial air failure and stale unit/location changes; run `cargo test --workspace glance` red.
- [ ] Extend forecast and poll with independent air request, validate fields and freshness per spec; rerun green and commit weather only.

### Task 2: Options and photo service (server/src/{lib,art_mode,photos}.rs, server/Cargo.toml, Cargo.lock, server/tests/display.rs)
- [ ] Test `assert_eq!(snapshot["artMode"]["idleMode"], "art")` on old config and roundtrip all options. Test listing, thumbnails, no-store, symlink rejection, cross-account generation and paginated fixtures, revoked validation. Run focused workspace tests red.
- [ ] Implement shared interfaces with bounded local reads and Jellyfin library/item access checks. Keep remote work outside locks. Re-run service tests green and commit.

Both clients: test interrupted idle, lost reporting or polling, excluded screens, manual persistence on play, both auto destinations, late replies, and hung validation independent of rotation. Service tests include legacy saves and stale-generation commands.

### Task 3: Chromium (web/{display,art-mode,at-a-glance}.js, web/index.html, web/display.css, tests/*.mjs)
- [ ] Fake-time and fake-fetch tests: `assert.equal(visible, true)` after 300000ms idle with empty local folder, false on play; cover revoked preloads, single images and settings changes. Run `node --test tests/*.mjs` red.
- [ ] Wire shared controller, weather, clock, controls and layers per spec. Exercise all sources and both layouts; run Node tests green and commit web paths.

### Task 4: Native (native/src/{backend,main,dashboard,art_picker,art_mode,cover,at_a_glance}.rs, native/ui/*.slint)
- [ ] Extend existing software UI tests: `assert!(window.get_glance_visible())` or equivalent after idle, false on play, cancellation, offline, revocation, empty sources, settings touch and two layers. Run `cargo test --workspace --locked` filtered red.
- [ ] Implement shared frame selection and lifecycle, photo jobs, UI and settings per interfaces. Run native tests green and commit native paths.

### Task 5: Integration (server/src/lib.rs, README.md, tests)
- [ ] Verify new assets served, mock responses accepted in both clients, settings survive restart. Exercise generated pictures at 800 × 480, long strings, missing values, transitions and privacy. Repair uncovered regressions test-first.
- [ ] Document sources, attribution, idle and legacy settings. Run `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --workspace --locked --all-targets`, `node --test tests/*.mjs`. Require zero failures, independent review and scoped commit.
