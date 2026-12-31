# PeekBead Art Mode

Turn the Pi touchscreen into a digital album frame using covers encountered during Jellyfin playback. Support both native Slint and Chromium. Art Mode never controls playback, scans the library, or needs Jellyfin online to rotate saved covers.

## Approaches

Manual only works during music but requires intervention when idle. Automatic only makes a useful screensaver but interrupts the frame when music starts. **Both**, as chosen, let playback dismiss only the automatic frame. Keep mode and inactivity local to each display; share cache and preferences through the existing Rust service rather than maintaining separate collections.

## Display and interaction

- Offer Art Mode in the screen chooser. Manual mode persists through playback changes until a tap/click or Escape returns to the previous screen. Consume the exit input without activating underlying controls. Start normally after restart.
- Optional automatic mode (off by default): after five continuous minutes without interaction or active playback on the selected device, enter from the Jellyfin screen. Paused and idle count. Unknown playback (offline, polling suspended or no selected device) does not trigger automatic entry; manual mode and an already running frame can continue offline. Never cover settings, setup or Services. Restart the timer on exit. Starting or resuming playback returns automatic mode to Now Playing.
- Hide all app chrome, text, clock and status overlays. Center the entire uncropped cover at maximum fit over a dark, softly blurred fill from the same image. Crossfade both layers over two seconds, starting a new cover every 30 seconds by default. Preload the next image; avoid per-frame blur and unbounded decoded images on Pi 4.
- Shuffle distinct albums once per cycle, avoiding immediate repeats across cycles. Refresh membership during rotation. Skip unreadable files, hold a single usable cover still. With none, skip automatic entry and explain how to populate the cache on manual selection, outside the frame. Return if the last image disappears.
- Settings in both clients: automatic mode, rotation interval (default 30 seconds), maximum cache age (default 90 days). Persist and validate via the shared service.

## Approved extension: pinned artwork and touch search

A physical CD needs a stationary sleeve, not a slideshow. Manual entry offers Slideshow, Pin current album, or Choose an album. The latter opens a scrollable grid of cached covers (usable offline) and Search Jellyfin. Instead of relying on a desktop keyboard that may not appear, both clients show a built-in touch keyboard on search, with letters, spaces, digits, punctuation, backspace, clear, search and cancel. Support physical typing too. Fit 800 × 480 without obscuring input. Hide keyboard on submit and show selectable album titles and artists. Search only on request, scoped to the configured Jellyfin user, not a library scan. Only selecting an album downloads it into the shared cache. Treat explicit selection of a new cover as its initial retention date, not a playback event. Browsing cached items never renews age.

Pinned art uses the same fullscreen treatment, without rotation or indicators, and ignores playback changes. A tap or Escape exits; no persistent pin across restart. Preserve the displayed image in memory during expiry, but clear on connection replacement or auth denial. Never initiate playback. Explain empty, unavailable and failed requests outside the frame. Discard stale responses on cancel or account change.

## Cache constraints

- Save successful, validated artwork for the selected playback to local disk during normal use, including track changes while the frame is visible. Do not depend on the player UI requesting the image. Deduplicate by Jellyfin album identity where possible, otherwise stable artwork identity. Refresh changed artwork and record last play even on cache hits. Viewing slides, polling a paused track and restarting must not renew age.
- Survive restarts and temporary network loss. Never mix connections: purge when the saved connection is removed or replaced, discard stale in-flight work. No new unlink action. On confirmed authentication rejection block access and exit the frame until reauthorized; do not delete covers on network failures. Use opaque local identifiers, never expose tokens or arbitrary file paths. Keep the live artwork endpoint's current-selection checks intact.
- Expire by last play, not download date. Enforce a 500 MB artwork cap, evicting least recently played first. Prune on startup, writes, age changes and periodically during use. A corrupt cache or failed write must not disrupt playback.

## Builder decisions and proof

Builder chooses storage format, cache location following platform conventions, API, timing primitives, safe settings ranges and image processing strategy. Verify expiry, deduplication, size eviction, offline restart, connection isolation, shuffle and activation rules with deterministic tests. Exercise both clients with zero, one and multiple covers, playback changes, exit taps, and persisted settings. Check transitions at 800 × 480 and report any Pi-specific checks not run.
