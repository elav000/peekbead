import { $, text } from "./ui.js";
import { FADE_MS, artRequest, coversUrl, photosUrl } from "./art-mode.js";

export function weatherCondition(code, day) {
  if (code === 0 || code === 1) return [day ? "☀︎" : "☾", code ? "Mostly clear" : "Clear"];
  if (code === 2 || code === 3) return ["☁︎", code === 2 ? "Partly cloudy" : "Overcast"];
  if (code === 45 || code === 48) return ["≋", "Fog"];
  if (code >= 95) return ["ϟ", "Thunderstorms"];
  if ([71, 73, 75, 77, 85, 86].includes(code)) return ["❄︎", "Snow"];
  if (code >= 51 && code <= 82) return ["☂︎", "Rain"];
  return ["", "Current temperature"];
}

const categories = [
  [50, "good", "Good"], [100, "moderate", "Moderate"],
  [150, "sensitive", "Unhealthy for sensitive groups"], [200, "unhealthy", "Unhealthy"],
  [300, "very", "Very unhealthy"], [Infinity, "hazardous", "Hazardous"],
];

export function glanceReadings(weather) {
  if (!weather?.location) return null;
  const data = ("details" in weather ? weather.details : weather.observation) ?? {};
  const degrees = value => value == null ? "—" : `${value}°`;
  const air = data.aqi == null ? null : categories.find(([max]) => data.aqi <= max);
  const [symbol, condition] = weatherCondition(data.code, data.day);
  const offset = data.precip && data.precipHours != null ? ` in ${data.precipHours}h` : "";
  return {
    place: weather.location.label, temperature: degrees(data.temperature), high: degrees(data.high), low: degrees(data.low),
    condition: symbol ? condition : "—", feelsLike: degrees(data.feelsLike),
    precip: data.precip == null ? "—" : `${data.precip}%${offset}`,
    wind: data.wind == null ? "—" : `${data.wind} ${weather.unit === "F" ? "mph" : "km/h"}`,
    aqi: air ? `${data.aqi} · ${air[2]}` : "—", category: air?.[1] ?? "",
    stale: Boolean(data.stale), aqiStale: Boolean(data.aqiStale),
  };
}

export function dashboardDisplay(overlay) {
  const layers = overlay.querySelectorAll("canvas");
  function fit() {
    $("#dashboard-body").style.transform = `scale(${Math.min(innerWidth / 800, innerHeight / 480)})`;
  }
  window.addEventListener("resize", fit);
  fit();
  const marks = $("#dashboard-marks");
  for (let i = 0; i < 12; i++) {
    const tick = document.createElementNS(marks.namespaceURI, "path");
    tick.setAttribute("d", "M0 -111V-89");
    tick.setAttribute("transform", `rotate(${i * 30})`);
    marks.append(tick);
  }
  let front = null;
  let cleanup;

  function clock(date) {
    if (!overlay.open) return;
    const minutes = date.getMinutes() + date.getSeconds() / 60;
    $("#dashboard-hour").setAttribute("transform", `rotate(${date.getHours() * 30 + minutes / 2})`);
    $("#dashboard-minute").setAttribute("transform", `rotate(${minutes * 6})`);
    $("#dashboard-second").setAttribute("transform", `rotate(${date.getSeconds() * 6})`);
  }

  function update(snapshot) {
    if (!overlay.open) return;
    $("#dashboard-second").style.display = snapshot?.atAGlance?.secondHand ? "" : "none";
    const readings = glanceReadings(snapshot?.glance);
    $("#dashboard-hint").hidden = Boolean(readings);
    $("#dashboard-weather").hidden = !readings;
    if (!readings) return;
    const { category, stale, aqiStale, ...values } = readings;
    for (const [field, value] of Object.entries(values)) text(`#dashboard-${field}`, value);
    $("#dashboard-aqi").dataset.category = category;
    $("#dashboard-stale").hidden = !stale;
    $("#dashboard-air-stale").hidden = !aqiStale;
  }

  function render({ visible, current, source }) {
    clearTimeout(cleanup);
    if (!current) {
      front = null;
      for (const canvas of layers) canvas.width = 0;
      layers[1].style.opacity = "0";
      overlay.dataset.slide = "";
      if (!visible) overlay.close();
      else if (!overlay.open) overlay.showModal();
      return;
    }
    overlay.dataset.slide = source;
    const previous = front;
    front = previous === 0 ? 1 : 0;
    const canvas = layers[front];
    // Transfer ownership, rather than retaining both a bitmap and a copy.
    canvas.width = current.image.width;
    canvas.height = current.image.height;
    canvas.getContext("bitmaprenderer").transferFromImageBitmap(current.image);
    layers[1].style.opacity = String(front);
    if (previous !== null) cleanup = setTimeout(() => { layers[previous].width = 0; }, FADE_MS);
  }
  return { render, update, clock };
}

export function dashboardSettings({ send, backPanel, issue, find = $, fetch = globalThis.fetch,
  option = (name, id) => new Option(name, id) }) {
  const slideshow = find("#dashboard-slideshow");
  const source = find("#slide-source");
  const library = find("#photo-library");
  const seconds = find("#second-hand");
  const status = find("#photo-status");
  const save = find("#dashboard-save");
  let settings;
  let art;
  let request;

  function close() {
    request?.abort();
    settings = null;
    library.replaceChildren();
  }

  async function refresh() {
    request?.abort();
    request = new AbortController();
    const { signal } = request;
    const local = source.value === "local";
    const remote = source.value === "jellyfin";
    find("#photo-folder").hidden = !local;
    find("#library-choice").hidden = !remote;
    status.textContent = "";
    if (!settings) return;
    const { generation } = settings;
    try {
      if (remote) {
        const selected = library.value;
        library.disabled = true;
        status.textContent = "Looking for photo libraries…";
        const url = photosUrl(generation, "libraries");
        const items = await (await artRequest(fetch, url, signal)).json();
        signal.throwIfAborted();
        library.replaceChildren(option("Choose a library", ""), ...items.map(item => option(item.name, item.id)));
        if (selected && !items.some(item => item.id === selected)) {
          library.append(option("Saved library unavailable", selected));
        }
        library.value = selected;
        library.disabled = false;
        if (!items.length) { status.textContent = "No photo libraries are available to this account."; return; }
        status.textContent = "";
        if (!selected) { status.textContent = "Choose a photo library."; return; }
      }
      if (!slideshow.checked) return;
      if (settings.source !== source.value || (remote && settings.libraryId !== library.value)) {
        status.textContent = "Save to check this source.";
        return;
      }
      if (source.value === "covers" && !art.available) {
        status.textContent = "Connect to Jellyfin to use album covers.";
        return;
      }
      const url = source.value === "covers" ? coversUrl(art.generation) : photosUrl(generation);
      const ids = await (await artRequest(fetch, url, signal)).json();
      signal.throwIfAborted();
      status.textContent = ids.length ? issue() : source.value === "covers" ? "No saved album covers." : "No photos found.";
    } catch (error) {
      if (!signal.aborted) status.textContent = error.message;
    }
  }

  function sync(snapshot) {
    const next = snapshot?.atAGlance;
    save.disabled = !next;
    if (!next) {
      close();
      status.textContent = "Waiting for the local display to reconnect.";
      return;
    }
    const coversChanged = art?.generation !== snapshot.artMode.generation || art?.available !== snapshot.artMode.available;
    art = snapshot.artMode;
    if (next.generation === settings?.generation) {
      if (next.secondHand !== settings.secondHand) seconds.checked = next.secondHand;
      settings = next;
      if (coversChanged && source.value === "covers") return refresh();
      return;
    }
    settings = next;
    slideshow.checked = settings.slideshow;
    seconds.checked = settings.secondHand;
    source.value = settings.source;
    library.replaceChildren(option("Choose a library", ""));
    if (settings.libraryId) library.append(option("Saved library", settings.libraryId));
    library.value = settings.libraryId;
    find("#photo-folder").textContent = `Create ${settings.folder} on the display host and add JPEG, PNG or WebP files.`;
    return refresh();
  }

  source.onchange = slideshow.onchange = refresh;
  library.onchange = () => {
    request?.abort();
    status.textContent = library.value ? "Save to check this library." : "Choose a photo library.";
  };
  find("#dashboard-form").onsubmit = async event => {
    event.preventDefault();
    if (!settings) return;
    const result = await send("at-a-glance", { generation: settings.generation, source: source.value,
      libraryId: library.value, secondHand: seconds.checked, slideshow: slideshow.checked });
    if (result) backPanel();
  };
  return { sync, close };
}
