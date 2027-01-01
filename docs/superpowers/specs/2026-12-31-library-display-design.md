# Artwork library and display brightness

Extend Art Mode on the Raspberry Pi 4 (800 × 480), both Slint and Chromium. Supersedes the original no-scan rule and 500 MB cap. Leave the existing 180-second user setting intact and never command playback.

## Approaches

Collecting only during playback missed the paused Daft Punk album. A random 100 would get a slideshow started but omit most of the collection. Use the approved full, incremental Jellyfin sync **and** priority collection of Now Playing. Use the Pi’s writable hardware backlight rather than dimming pixels. A shared Rust service controls the one physical screen; clients do not get filesystem access.

## Artwork Library

- Settings → Artwork Library shows cached count, storage used / 2 GB, last successful sync, progress, partial/full/error state, Sync now, confirmed Clear cache, and independent automatic sync and Now Playing switches. Default both on. Clear cancels downloads, forgets local covers and pauses automatic refill until explicitly reenabled. Never change Jellyfin.
- Fetch all visible music albums in bounded pages for the configured user. Seed on first eligible run, then every 24 hours and on manual request. Download only missing or changed covers, one background download at a time, yielding to selected playback. Do not block interactive pinning, rendering, controls or polling. Resume after restart by inspecting existing entries. Back off after failure. Never treat a partial listing as evidence of deletion.
- Preserve the existing private, connection-scoped archive and denial guards. Cancel stale work on replacement, denial, clear or disabling automatic sync. Validate image bytes; skip unavailable art. Avoid a full index rewrite per seeded image and repeated full-disk scans on every slide. Report skipped or failed items. A failed refresh keeps last usable artwork.
- Deduplicate by album and revision. Collect a missing selected cover even on a paused first observation. Pause, startup, browsing and library verification never refresh last-play timestamps. Keep confirmed library members while present. When a completed listing no longer contains an album, ordinary retention applies (90 days by default), starting at the first confirmed removal or a later play. Repeated scans must not move that date. Respect 2,000,000,000 bytes and leave disk headroom. Stop bulk imports rather than churning existing covers when full; give new Now Playing and manual selections priority over bulk-only covers.

## Display

- Settings → Display offers live brightness, 10/25/50/100% presets, optional separate Art Mode brightness and optional local-time night schedule. Save preferences across restart. First run keeps actual hardware brightness; overrides start disabled with suggested 50% Art and 15% night, 22:00–07:00. Clamp to 5–100%, reject invalid schedules. Night caps the current mode so a dimmer screen never brightens at bedtime.
- The service discovers a supported writable Linux backlight under `/sys/class/backlight` (Pi verified `10-0045`, max 255). No elevated privileges, client-supplied paths, shell commands or software dimming. Hide controls on unsupported hardware. Bound write frequency while dragging, avoid redundant writes and report failed writes without crashing.
- Report actual frame visibility, including pinned and automatic frames, over each existing display socket. Apply Art brightness while any live display shows art, restore the applicable level on exit/disconnect. Evaluate night boundaries without user input. Keep frames free of controls. Test with a fake backlight before a reversible real-Pi check.
