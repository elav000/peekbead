# PeekBead

Turn a Raspberry Pi 4 touchscreen into a Jellyfin remote and a digital album frame. Follow playback and control your player, or switch to **Art Mode** for a fullscreen slideshow of your album covers. Search Jellyfin with the touch keyboard and pin its cover without starting playback.

PeekBead runs as a native Slint app or in Chromium. **At a Glance** shows a clock, weather and optional photos while the player is idle. Saved covers work offline, and the Services screen lets you check HTTP endpoints on your network.

[Install on Pi](#install-on-a-raspberry-pi-4) · [Connect Jellyfin](#connect-jellyfin) · [At a Glance](#at-a-glance) · [Art Mode](#art-mode) · [Display brightness](#display-brightness) · [Update over SSH](#refresh-peekbead-over-ssh) · [Try on macOS](#try-it-on-macos)

![PeekBead’s Now Playing screen showing A Quiet Orbit, album artwork, playback controls and track progress.](docs/now-playing.png)

## Install on a Raspberry Pi 4

1. Make sure your Pi can reach your Jellyfin server. Use a 64-bit desktop installation with ARM64 userspace. Connect the original touchscreen to the Pi 4’s DSI **DISPLAY** connector and set its orientation in your desktop display settings. [Touch Display setup](https://www.raspberrypi.com/documentation/accessories/display.html)
2. Clone the repo for the desktop shortcut and service files.

   ```sh
   git clone https://github.com/elav000/peekbead.git ~/peekbead
   ```

3. Download `peekbead-ubuntu-22.04-arm` from a successful [GitHub Actions build](https://github.com/elav000/peekbead/actions/workflows/ci.yml), or [build from source](#build-from-source). For the download, extract the ZIP and the tar archive inside. Run these commands from the extracted folder.

   ```sh
   install -Dm755 peekbead-slint ~/.local/bin/peekbead-slint &&
     install -Dm755 peekbead ~/.local/bin/peekbead
   ```

   If the downloaded app reports missing graphics libraries, install `libgl1 libegl1 libfontconfig1 libxkbcommon0 libxkbcommon-x11-0` with apt.
4. Run `sh ~/peekbead/deploy/install-native-shortcut.sh`, then open **PeekBead** from the desktop. It opens fullscreen. Press **Esc** to leave fullscreen. If you prefer Chromium, see [Browser mode](#browser-mode).

### Build from source

Install [Rust 1.95 or newer](https://www.rust-lang.org/tools/install) and the Pi build packages, then build from the checkout.

```sh
sudo apt install build-essential cmake pkg-config libfontconfig1-dev \
  libgl1-mesa-dev libwayland-dev libx11-xcb-dev libxcb1-dev \
  libxkbcommon-dev libxkbcommon-x11-dev

cd ~/peekbead &&
  cargo build --locked --release --workspace &&
  install -Dm755 target/release/peekbead-slint ~/.local/bin/peekbead-slint &&
  install -Dm755 target/release/peekbead ~/.local/bin/peekbead
```

## Refresh PeekBead over SSH

Close the native window if it’s open. Pull the update as your Pi desktop user.

```sh
cd ~/peekbead && git pull --ff-only
```

Replace both binaries using the matching ARM64 download or the [source build commands](#build-from-source). The update reads your existing Jellyfin connection, pinned device, and display settings from `~/.config/peekbead/`.

- **Desktop app** · Reopen the shortcut. If you’re switching from the old browser service, run `systemctl --user disable --now peekbead.service` once to free port 8765, then create the shortcut as in step 4.
- **Existing Chromium service** · Install the updated unit and reload Chromium after the restart.

  ```sh
  install -D -m 644 deploy/peekbead.service ~/.config/systemd/user/peekbead.service &&
    systemctl --user daemon-reload &&
    systemctl --user restart peekbead.service
  ```

Check either display over SSH with `curl -fsS http://127.0.0.1:8765/health`. Expect `{"ready":true}`.

## Connect Jellyfin

1. Enable **Quick Connect** on your Jellyfin server. If Jellyfin sees the Pi as remote, check the account’s remote access permissions. [Quick Connect](https://jellyfin.org/docs/general/server/quick-connect/) · [Networking](https://jellyfin.org/docs/general/post-install/networking/)
2. In PeekBead, go to **Settings → Jellyfin → Connection** and enter the server URL. Approve the code from **Settings → Quick Connect** in Jellyfin.
3. Open **Devices**, select a player, and optionally pin it or give it a nickname.

Using an admin account requires **Allow administrator sign-in**. To see devices from other accounts, enable shared device discovery. Non-admin accounts also need Jellyfin’s **Allow remote control of other users** permission. [Jellyfin user permissions](https://jellyfin.org/docs/general/server/users/adding-managing-users/)

Quick Connect saves the access token in `~/.config/peekbead/connection.json` by default. The file stores the token in plaintext with owner-only `0600` permissions. An admin token carries admin access.

- **Settings** has themes, cover layouts and styling, title scrolling, and clock and weather options. Tap a blank area to reveal the controls during playback. [Weather by Open-Meteo](https://open-meteo.com/)
- **Modules → Services → Manage services** adds health URLs for your NAS, containers, or other home services.
- **Settings → Jellyfin → Updates** pauses playback polling, not the separate artwork sync. Playback checks also pause when no visible screen is following Jellyfin. Players that support Jellyfin remote control get previous, play/pause, and next buttons.

## At a Glance

Open **Modules → At a Glance** for an analog clock and weather. The clock uses the display’s local time, regardless of the player’s clock style. Manual entry works without Jellyfin and stays open even if music starts. Tap anywhere or press **Escape** to return to the player. Neither opening nor closing the dashboard changes playback.

- **Settings → Clock & weather** · Search for a city, choose a result and save. °F uses mph; °C uses km/h. The dashboard shows the city’s daily high and low, current conditions, feels-like temperature, wind and US Air Quality Index (AQI). **Precip** shows the highest hourly chance in the next four hours and when it first occurs. Dashes mean missing readings; the forecast and AQI can go stale independently.
- **Settings → At a Glance** · Enable the second hand or slideshow (both off by default), choose a source and save. Displays using the same service share these settings across restarts. The dashboard uses normal brightness and the night cap, not the Art Mode override.

Weather and location search by [Open-Meteo](https://open-meteo.com/). Air quality data from the [Copernicus Atmosphere Monitoring Service (CAMS)](https://atmosphere.copernicus.eu/) via [Open-Meteo Air Quality](https://open-meteo.com/en/docs/air-quality-api).

### Slideshow sources

- **Local photos** (default) · On the machine running the PeekBead service, run `mkdir -p ~/Pictures/PeekBead` as the service user. Copy JPEG, PNG or WebP files directly into that folder. Settings shows the exact path. PeekBead only reads the files, never uploads them and skips subfolders, symlinks and files over 16 MiB.
- **Album covers** · Reuse the [Artwork Library](#artwork-library), including saved covers while Jellyfin is offline. No extra sync is needed.
- **Jellyfin photos** · Choose one photo library visible to the signed-in account. PeekBead includes nested photos and requests scaled images as needed, without saving a copy to disk. It checks access before showing a preloaded image and at least every five minutes, even for one photo. Denied or removed photos clear immediately on detection. If access can’t be confirmed, photos disappear when the five-minute check expires. Changing account or server clears the library selection.

Personal photos stay out of the album cache, picker and fullscreen Art Mode. Slides shuffle without repeating until the cycle ends, fit without cropping and crossfade over two seconds. A single image stays still. If no usable slides are available, the clock and weather expand. Check **Settings → At a Glance** for the cause. PeekBead retries at the next slide interval.

### Automatic display

In **Settings → Idle & Art Mode**, choose **Off** (default), **Art Mode** or **At a Glance**. After five uninterrupted minutes idle or paused on the Jellyfin player, the selected view opens automatically. This requires a reporting device and active playback polling. Interaction resets the timer; setup, menus, settings and Services stay uncovered. When playback starts, an automatic view returns to Now Playing on the next update.

Both slideshows use the same interval (30 seconds by default, 5–3600 seconds). Cover retention (90 days by default, 1–365 days) applies only to the Artwork Library. Upgrading keeps your current interval and retention. The old automatic switch maps to **Art Mode** if enabled and **Off** if disabled or absent. Saving unrelated settings from an older client with `automatic: false` won’t turn off **At a Glance**.

## Art Mode

Open **Modules → Art Mode** in either display to show album covers. Art Mode and library sync never start, pause or change playback.

![Art Mode showing the same sunset cover centered over a blurred backdrop, with no controls or text.](docs/art-mode.png)

Art Mode keeps the entire cover in view. Detailed artwork fills the margins with a darkened blur. Mostly solid covers get a soft gradient instead, with a hint of accent color on dark sleeves.

- **Slideshow** shuffles saved covers, showing each once per cycle. A single cover stays still. Covers crossfade over two seconds.
- **Pin current album** holds the selected player's cover, even when paused. **Choose an album** lets you scroll through saved covers offline or **Search Jellyfin** by album title with the touch keyboard or a physical keyboard. Submit to search the connected account; only selecting a result saves its artwork.
- Tap, click or press **Escape** to return to the previous screen. Manual slideshows and pins ignore playback changes and don't reopen on restart. Each display runs independently.

Set [automatic display](#automatic-display), slide interval and cover retention in **Settings → Idle & Art Mode**. The browser and native app share these settings and the cache when using the same service.

### Artwork Library

**Settings → Artwork Library** shows saved cover count, storage, last completed sync, progress and skipped or failed items. The two switches start **on** and work independently of automatic slideshow entry:

- **Automatic sync** lists every music album visible to the connected Jellyfin account on first use and every 24 hours. PeekBead downloads only missing or changed covers, one at a time. **Sync now** also works with automatic sync off.
- **Now Playing** gives the selected album priority, even if first seen paused. Browsing, syncing and paused polling don’t renew last play.
- **Clear cache** asks for confirmation, cancels downloads, deletes local covers and turns **both** switches off. Reenable either to resume automatic collection. It doesn’t change Jellyfin or your slideshow interval.

The service keeps up to **2 GB (2,000,000,000 bytes)** of covers in `~/.cache/peekbead/art-mode/` (`$XDG_CACHE_HOME/peekbead/art-mode/` if set, or `$PEEKBEAD_HOME/cache/art-mode/` with a custom home). Confirmed library members don’t age out. When a completed listing first confirms removal, the retention period starts then or at a later play. Non-library covers age from collection or last play. Saved covers survive restarts and Jellyfin outages; authentication rejection blocks access, and replacing or removing the saved connection clears its cache.

**Partial sync** can mean missing artwork or an interrupted listing. Check album images, account access and connectivity, then retry **Sync now**. An incomplete listing won’t remove existing members. For **Storage full**, free disk space (PeekBead reserves 512 MiB) or review the 2 GB limit. Bulk downloads stop at capacity; playback and manually selected covers can replace lower-priority covers.

## Display brightness

**Settings → Display** controls the Pi’s physical backlight, including outside Art Mode. On first use PeekBead keeps the existing brightness (for example, 102 of 255 is 40%). Drag **Normal** from 5–100% or tap **10%, 25%, 50% or 100%**. Changes save automatically and apply across both clients. The current reading shows the last successfully applied level.

- **Art Mode** is off by default, with a suggested level of 50%. Enable it for a separate brightness while any connected display shows a fullscreen Art Mode slideshow or pinned cover. The last display to exit or disconnect releases the override.
- **Night cap** is off by default, with a suggested limit of 15% from 22:00 to 07:00. Use **− / +** for hours and minutes in the Pi’s local time. Start and end must differ. The cap can only dim the active level, never brighten it.

If **Display** is missing, check that the Pi has a Linux backlight under `/sys/class/backlight/` (for example `10-0045`) and that the user running the service can read `max_brightness` and read and write `brightness`. Check device permissions and restart the service after correcting access. Don’t run PeekBead as root. Controls are hidden in demo mode and on unsupported hardware. If a write fails, PeekBead reports the error and retries; it doesn’t dim the image in software.

## Browser mode

Open [the local display](http://127.0.0.1:8765) in Chromium while the native app is running, or run `~/.local/bin/peekbead` for browser-only use.

To start the browser service at login, run this from the checkout.

```sh
install -D -m 644 deploy/peekbead.service ~/.config/systemd/user/peekbead.service &&
  systemctl --user daemon-reload &&
  systemctl --user enable --now peekbead.service
```

Use `peekbead-slint --connect` to attach a native window to the running service. For optional Labwc browser autostart, add `"$HOME/peekbead/deploy/launch-kiosk.sh" &` to `~/.config/labwc/autostart`.

## Try it on macOS

With [Rust 1.95 or newer](https://www.rust-lang.org/tools/install), run from the checkout.

```sh
cargo run --locked -p peekbead-slint -- --demo
```

Choose **Devices → Desk Speakers** for the demo album art, or view the same demo in [your browser](http://127.0.0.1:8765).

## Development and credits

The Rust service lives in [server/](server/), the Slint app in [native/](native/), and the browser UI in [web/](web/). See the [original spec](docs/Spec.md) for design notes.

<details>
<summary>Architecture diagram</summary>

![PeekBead’s native and browser interfaces connect to a local Rust service that handles Jellyfin, service checks, weather, and settings.](docs/architecture.svg)

[Editable Excalidraw drawing](docs/architecture.excalidraw) · [Diagram source](docs/architecture.flow.json)

</details>

The themes and codec badge draw on [Spotifast](https://github.com/crmne/spotifast), [FastFrame](https://github.com/crmne/fastframe), and [Tumlo](https://github.com/elav000/tumlo). The screenshots show the native app at 800 × 480 with fictional playback and generated cover art.

[MIT License](LICENSE) · [Third-party notices](THIRD_PARTY_NOTICES.md)
