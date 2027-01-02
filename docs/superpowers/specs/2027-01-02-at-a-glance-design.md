# At a Glance — 2027-01-02

## Intent
Make the Pi useful across the room when music is paused or stopped. Add Modules → At a Glance to both native Slint and Chromium at 800 × 480. Keep existing Now Playing and fullscreen Art Mode, including pinning. No playback commands, new account, external photo service, or always-visible controls.

## Approaches
Use the selected shared slideshow approach: one rotation controller per client with interchangeable sources and renderers. Reuse Art Mode’s library, shuffle, preload and transition behavior without tying dashboard visibility to image availability. An independent slideshow would isolate the change but duplicate failure handling and timing. Shrinking the whole Art Mode overlay would couple clock visibility to Jellyfin and waste work on full-screen backgrounds. Support both local and Jellyfin photos rather than requiring a media server for personal pictures or excluding existing Jellyfin photo libraries.

## Display and controls
Dark background, high contrast, no navigation rail. Tap anywhere to return to the player and reset idle timing. Manual launch stays open until dismissed. Settings → At a Glance persists layout, source and second hand across clients and restarts; independent of player clock style. Apply layout, source and library changes on the next settings snapshot across clients, clearing both old frames before loading replacements. Apply the second-hand toggle without restarting rotation. Default to clock + weather; default slideshow source is local photos.

```
  analog clock      York       ↑73°       optional photo
  hour marks        68°        ↓52°       or album cover
                    Partly cloudy
                    Precip   35% in 4h
                    Wind        13 mph
                    AQI      32 · Good
                    Feels like     65°
```

Follow the compact mockup: centered 232px analog clock, rounded ticks, no numerals, white hands and small orange pivot. Local device time; optional second hand off by default. Three-column weather block ~214 × 232px, 52px temperature, 17px details. Square 238px cover or 218 × 324px photo region; fit uncropped, preserve aspect and orientation. Without imagery, enlarge clock to ~326px, temperature to 66px and details to 20px. Truncate long place names before values; never clip data. Do not redraw pictures each clock tick.

## Weather
Extend the existing server-side Open-Meteo polling, location search, unit setting and freshness handling; preserve player fields. Request location-local daily high/low, conditions, temperature, apparent temperature, wind (mph for °F, km/h for °C), and the highest hourly precipitation probability over the next four hours, labeled with its offset (earliest tie). Show zero as 0%. Separately fetch current US AQI for that location from Open-Meteo Air Quality; show number plus category and color, not Canadian AQHI. Include provider attribution in settings and README. No new polling per client. Handle missing fields independently with dashes; indicate stale data, never mix locations or units. With no location, show a brief settings hint and keep the clock running.

## Slideshow and privacy
Use existing persisted slideshow interval (retain existing defaults and configured values, including 180s), shuffle without repeats until exhausted, skip broken files, hold a single image, preload one next image and crossfade only the image over two seconds. Preserve Art Mode sync and cache limits; never put personal photos in the album cache, picker or Art Mode. Keep at most current and next display-sized photos in memory, including during transitions. Cancel obsolete requests and discard late results after exit or source/account change.

- Album covers: existing generation-scoped cached library. No new scan or second download pipeline.
- Local: dedicated `~/Pictures/PeekBead` directory on service host; document creation and show path in settings. Only immediate regular JPEG, PNG and WebP files, no symlinks. Read-only, bounded decoding with orientation correction, no arbitrary paths supplied by clients. Refresh listings on entry and each cycle. Never upload local photos.
- Jellyfin: choose one photo library visible to the signed-in user in settings. Page through Photo items recursively, request scaled primary images through the service using existing authentication. No automatic whole-library download, no persistent photo cache. Forget selection on account/server changes. While displayed, recheck library and current item access at least every five minutes, even for a single image, and before showing a preloaded image. Immediately clear both photos on authorization failure or removal; if offline, hide them when the five-minute access check expires until access is confirmed. No silent switch to other libraries.
- Serve only opaque, source-scoped image IDs with existing same-origin/loopback safeguards and no-store responses. If unavailable, empty or all broken, use the two-column layout, explain the issue in settings, and retry on the next interval. Clock and weather do not depend on a valid slide. No photo management, remote folder browser or cloud sync.

## Idle behavior
Replace the Art Mode automatic toggle with one shared selector: Off / Art Mode / At a Glance. Migrate existing true to Art Mode, false or absent to Off; preserve interval, retention and all unrelated settings. One authoritative choice, not competing timers. Preserve five uninterrupted minutes idle or paused on the Jellyfin player with a reporting device and active polling. Activity resets the timer; never cover setup, menus, settings or Services. Continue following playback while automatically displayed; playing returns immediately to Now Playing on the next playback update. Use normal brightness and existing nighttime cap for At a Glance, not the fullscreen Art Mode override. No change to manual Art Mode behavior.

## Verification and builder discretion
Test settings migration, weather/timezone and partial outages, photo isolation and authorization, pagination, corrupt/empty/single sources, rotation, cancellation, both automatic destinations and manual behavior. Exercise both clients at 800 × 480 with generated pictures, long labels, negative temperatures, second hand on/off, offline cases, and transitions; regress fullscreen Art Mode. Run locked Rust workspace tests, formatting, strict Clippy and Node tests. Document configuration and sources. Exact API shapes, module boundaries, bounded decode limits and rendering primitives are builder choices. No deployment as part of this design.
