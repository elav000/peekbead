const IDLE_MS = 5 * 60 * 1000;
const PHOTO_ACCESS_MS = 5 * 60 * 1000;
export const FADE_MS = 2000;
const denied = status => [401, 403, 404, 409].includes(status);

export function photosUrl(generation, id) {
  const path = id ? `/${encodeURIComponent(id)}` : "";
  return `/api/photos${path}?generation=${encodeURIComponent(generation)}`;
}

export function idleMode(settings) {
  return settings?.idleMode ?? (settings?.automatic ? "art" : "off");
}

export function coversUrl(generation, id, thumbnail = false) {
  const path = id ? `/${encodeURIComponent(id)}${thumbnail ? "/thumbnail" : ""}` : "";
  return `/api/art-mode/covers${path}?generation=${encodeURIComponent(generation)}`;
}

export async function artRequest(fetch, url, signal, body) {
  const response = await fetch(url, {
    signal, cache: "no-store",
    ...(body && { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }),
  });
  if (!response.ok) {
    const result = await response.json().catch(() => null);
    const fallback = url.startsWith("/api/photos") ? "Could not load photos." : "Could not load album covers. Try again.";
    const error = new Error(result?.error ?? fallback);
    error.status = response.status;
    throw error;
  }
  return response;
}

export function createArtMode({ now = () => performance.now(), accessNow = now, random = Math.random, fetch = globalThis.fetch,
  render, renderGlance, visibilityChanged, decode = blob => createImageBitmap(blob) }) {
  let settings;
  let dashboard;
  let device;
  let idleSince = null;
  let canStart = false;
  let connected = false;
  let session = null;
  let issue = "";

  function release(run) {
    clearTimeout(run.expiry);
    run.controller.abort();
    run.current?.image.close();
    run.next?.image.close();
    run.current = run.next = null;
  }

  function exit() {
    idleSince = canStart ? now() : null;
    if (!session) return;
    const run = session;
    session = null;
    const visible = Boolean(run.current);
    release(run);
    if (run.glance) renderGlance({ visible: false, current: null });
    else if (visible) {
      render({ mode: null, current: null, next: null });
      visibilityChanged?.();
    }
  }

  function activity() {
    if (session?.mode === "automatic" && !session.glance && !session.current) exit();
    idleSince = canStart ? now() : null;
  }

  function sync(snapshot, eligible, online) {
    const previous = settings;
    const oldDashboard = dashboard;
    settings = snapshot?.artMode;
    dashboard = snapshot?.atAGlance;
    connected = online;
    const destination = idleMode(settings);
    const changed = previous?.generation !== settings?.generation || previous?.available !== settings?.available;
    const slidesChanged = oldDashboard?.generation !== dashboard?.generation || (dashboard?.source === "covers" && changed);
    if (slidesChanged) issue = "";
    const selectedChanged = device !== snapshot?.selected;
    device = snapshot?.selected;
    const state = online && snapshot?.status === "ready" && !snapshot.updatesPaused && device &&
      snapshot.devices.find(item => item.id === device)?.state;
    const automatic = eligible && (destination === "glance" || (destination === "art" && settings.available));
    canStart = automatic && ["idle", "paused"].includes(state);
    if (!canStart) idleSince = null;
    else if (idleSince === null || selectedChanged || destination !== idleMode(previous) ||
        (destination === "art" && changed)) idleSince = now();
    if (!session) return;
    if (session.mode === "automatic" && (!automatic || destination !== (session.glance ? "glance" : "art") ||
        state === "playing" || (!session.current && !session.glance && (!canStart || selectedChanged)))) return exit();
    if (session.glance) {
      if (session.mode === "automatic" && online && (!canStart || selectedChanged)) return exit();
      if (slidesChanged) {
        // A removal can revoke the generation before its HTTP error arrives.
        // Re-listing immediately can revoke every new generation.
        const revoked = session.source === "jellyfin" && dashboard?.slideshow &&
          dashboard.source === "jellyfin" && dashboard.libraryId === oldDashboard.libraryId;
        return startGlance(session.mode, revoked);
      }
    } else if (changed || !settings?.available) return exit();
    // Hold displayed images across a lost local subscription. Never advance
    // from an unconfirmed scope; the private photo deadline still applies.
    if (!online) {
      if (!session.glance && !session.current) return exit();
      session.controller.abort();
    } else if (session.controller.signal.aborted) {
      session.controller = new AbortController();
      session.busy = false;
      if (session.current) session.current.checking = false;
      if (session.glance && session.shownAt == null && session.source) return advance(session);
    }
  }

  // Don't wait for a denial's response body before releasing private frames.
  // Settings fetch the full service message separately.
  async function fetchPhoto(url, options) {
    const response = await fetch(url, options);
    if (denied(response.status)) {
      const error = new Error(`Photo access unavailable (${response.status}).`);
      error.status = response.status;
      throw error;
    }
    return response;
  }

  function slideRequest(run, signal, id, validate = false) {
    if (run.source === "covers") return artRequest(fetch, coversUrl(run.generation, id), signal);
    const url = photosUrl(run.generation, id) + (validate ? "&validate=1" : "");
    return artRequest(fetchPhoto, url, signal);
  }

  async function load(run, id, signal) {
    const authorizedAt = accessStart();
    let blob;
    try {
      const response = await slideRequest(run, signal, id);
      blob = await response.blob();
    } catch (error) {
      if (error.status !== (run.source === "covers" ? 404 : 422)) throw error;
      return null;
    }
    signal.throwIfAborted();
    let image;
    try { image = await decode(blob); } catch { return null; }
    if (signal.aborted) image.close();
    else return { id, image, authorizedAt };
    return null;
  }

  // Draw without replacement, retaining seen IDs across manifest refreshes.
  async function draw(run, ids, signal) {
    const usable = ids.filter(id => !run.broken.has(id));
    let bag = usable.filter(id => !run.seen.has(id));
    if (!bag.length) bag = usable;
    while (bag.length && !signal.aborted) {
      const choices = bag.length > 1 ? bag.filter(id => id !== run.current?.id) : bag;
      const id = choices[Math.floor(random() * choices.length)];
      if (id === run.current?.id) return null;
      const slide = await load(run, id, signal);
      if (slide) return slide;
      signal.throwIfAborted();
      run.broken.add(id);
      bag.splice(bag.indexOf(id), 1);
    }
    return null;
  }

  function clearGlance(run, message) {
    release(run);
    issue = message;
    run.controller = new AbortController();
    run.busy = false;
    run.fadeUntil = null;
    run.shownAt = now();
    run.ids = null;
    run.seen.clear();
    run.broken.clear();
    renderGlance({ visible: true, current: null });
  }

  function failed(run, error, signal, listing = false) {
    if (signal.aborted) return;
    if (run.glance) {
      issue = error.message;
      if (denied(error.status) || !run.current || (listing && run.source !== "jellyfin")) clearGlance(run, issue);
      else run.shownAt = now();
    } else if (denied(error.status) || !run.current) exit();
    else run.shownAt = now();
    return error.message;
  }

  // Monotonic time bounds clock rollbacks; wall time also counts device sleep.
  function accessStart() {
    return { monotonic: now(), wall: accessNow() };
  }

  function expiresIn({ monotonic, wall }) {
    return PHOTO_ACCESS_MS - Math.max(now() - monotonic, accessNow() - wall);
  }

  function armExpiry(run) {
    clearTimeout(run.expiry);
    run.expiry = setTimeout(() => clearGlance(run, "Photo access expired."), expiresIn(run.current.authorizedAt));
  }

  async function validate(run, slide, signal) {
    const started = accessStart();
    const result = await slideRequest(run, signal, slide.id, true);
    signal.throwIfAborted();
    if (result.status !== 204 || expiresIn(started) <= 0) throw Error("Photo access could not be confirmed.");
    return started;
  }

  async function renew(run, slide) {
    const { signal } = run.controller;
    slide.checking = true;
    try {
      const started = await validate(run, slide, signal);
      if (signal.aborted || slide !== run.current) return;
      if (expiresIn(slide.authorizedAt) <= 0) return clearGlance(run, "Photo access expired.");
      slide.authorizedAt = started;
      issue = "";
      armExpiry(run);
    } catch (error) {
      if (signal.aborted) return;
      if (denied(error.status)) clearGlance(run, error.message);
      else if (slide === run.current) {
        issue = error.message;
        slide.retryAt = now() + 15000;
      }
    } finally {
      if (!signal.aborted) slide.checking = false;
    }
  }

  async function preload(run, ids, signal) {
    const slide = await draw(run, ids, signal);
    if (signal.aborted) return slide?.image.close();
    run.next = slide;
    if (slide && !run.glance) render({ mode: run.mode, current: run.current, next: slide });
  }

  async function advance(run, pinnedId) {
    const { signal } = run.controller;
    run.busy = true;
    run.fadeUntil = null;
    const reuse = run.source === "jellyfin" && run.ids?.some(id => !run.seen.has(id) && !run.broken.has(id));
    let listing = !pinnedId && !reuse;
    try {
      let ids = pinnedId ? [pinnedId] : run.ids;
      if (listing) {
        ids = await (await slideRequest(run, signal)).json();
        signal.throwIfAborted();
        const present = new Set(ids);
        listing = false;
        for (const id of run.broken) if (!present.has(id)) run.broken.delete(id);
        for (const id of run.seen) if (!present.has(id)) run.seen.delete(id);
        if (run.next && !present.has(run.next.id)) {
          run.next.image.close();
          run.next = null;
        }
        if (run.source === "jellyfin" && run.current && !present.has(run.current.id)) {
          return clearGlance(run, "Photo removed from the library.");
        }
        if (run.glance) run.ids = ids;
      }
      if (run.next && run.source === "jellyfin") {
        run.next.authorizedAt = await validate(run, run.next, signal);
        signal.throwIfAborted();
      }
      const slide = run.next ?? await draw(run, ids, signal);
      if (signal.aborted) {
        if (slide && slide !== run.next) slide.image.close();
        return;
      }
      run.shownAt = now();
      if (!slide) {
        if (ids.includes(run.current?.id)) return;
        const message = run.source === "covers" ? "No usable covers yet. Play music on Jellyfin or choose an album to save its cover."
          : ids.length ? "No usable photos. Check the image files." : "No photos found in this folder or library.";
        if (run.glance) return clearGlance(run, message);
        exit();
        return message;
      }
      const entering = !run.current;
      const old = run.current;
      old?.image.close();
      run.current = slide;
      run.next = null;
      // A preload may wrap the shuffle before the cycle's manifest refresh.
      if (run.seen.has(slide.id)) run.seen.clear();
      run.seen.add(slide.id);
      if (run.glance) {
        if (run.source === "jellyfin") {
          if (expiresIn(slide.authorizedAt) <= 0) return clearGlance(run, "Photo access expired.");
          armExpiry(run);
        }
        issue = "";
        // Don't fade a previous image past its own authorization deadline.
        const cut = old && run.source === "jellyfin" && expiresIn(old.authorizedAt) <= FADE_MS;
        if (cut) renderGlance({ visible: true, current: null });
        renderGlance({ visible: true, current: slide, source: run.source });
        if (old && !cut) {
          run.fadeUntil = now() + FADE_MS;
          return;
        }
      } else {
        render({ mode: run.mode, current: slide, next: null });
        if (entering) visibilityChanged?.();
      }
      if (!pinnedId) await preload(run, ids, signal);
    } catch (error) {
      return failed(run, error, signal, listing);
    } finally {
      if (!signal.aborted) run.busy = false;
    }
  }

  function begin(mode, glance, source) {
    const generation = source === "covers" ? settings.generation : dashboard?.generation;
    session = { mode, glance, source, generation, controller: new AbortController(), broken: new Set(), seen: new Set() };
    return session;
  }

  function startGlance(mode, revoked = false) {
    if (session?.glance) release(session);
    else exit();
    let source = dashboard?.slideshow ? dashboard.source : null;
    if (source === "covers" && !settings?.available) {
      issue = "Connect to Jellyfin to use album covers.";
      source = null;
    }
    const run = begin(mode, true, source);
    renderGlance({ visible: true, current: null });
    if (revoked) {
      issue = "Photo access changed. Retrying at the next interval.";
      run.shownAt = now();
    }
    if (!connected) run.controller.abort();
    else if (source && !revoked) return advance(run);
  }

  function start(mode, pinnedId, signal) {
    exit();
    if (!connected || !settings?.available) return "Connect to Jellyfin to use Art Mode.";
    const run = begin(mode, false, "covers");
    signal?.addEventListener("abort", () => {
      if (session === run && !run.current) exit();
    }, { once: true });
    return advance(run, pinnedId);
  }

  function tick() {
    const run = session;
    if (!run) {
      if (connected && idleSince !== null && now() - idleSince >= IDLE_MS) {
        return idleMode(settings) === "glance" ? startGlance("automatic") : start("automatic");
      }
      return;
    }
    // This check must not wait behind a manifest, preload, validation or reconnect.
    if (run.source === "jellyfin" && run.current) {
      const remaining = expiresIn(run.current.authorizedAt);
      if (remaining <= 0) return clearGlance(run, "Photo access expired.");
      if (connected && remaining <= 60000 && !run.current.checking && !(run.current.retryAt > now())) {
        return renew(run, run.current);
      }
    }
    if (!connected || !run.source || run.busy || run.mode === "pinned") return;
    if (now() - run.shownAt >= settings.intervalSeconds * 1000) return advance(run);
    if (run.fadeUntil && now() >= run.fadeUntil) {
      run.fadeUntil = null;
      run.busy = true;
      const { signal } = run.controller;
      return preload(run, run.ids, signal).catch(error => failed(run, error, signal))
        .finally(() => { if (!signal.aborted) run.busy = false; });
    }
  }

  const view = screen => ({ screen, artVisible: Boolean(session?.current && !session.glance) });
  return { sync, activity, view, enterManual: (id, signal) => start(id ? "pinned" : "manual", id, signal),
    enterGlance: () => startGlance("manual"), issue: () => issue, exit, tick };
}

// Match native/src/cover.rs. Require a dominant tone, not just low saturation.
export function backgroundPalette(rgba) {
  const count = rgba.length / 4;
  if (!count) return null;
  const hist = Array.from({ length: 3 }, () => new Uint32Array(256));
  for (let i = 0; i < rgba.length; i += 4) {
    for (let c = 0; c < 3; c++) hist[c][rgba[i + c]]++;
  }
  const median = hist.map(bins => {
    let sum = 0;
    return bins.findIndex(n => (sum += n) > count / 2);
  });
  let flat = 0;
  let core = 0;
  let accents = 0;
  const accent = [0, 0, 0];
  for (let i = 0; i < rgba.length; i += 4) {
    const r = rgba[i], g = rgba[i + 1], b = rgba[i + 2];
    const distance = Math.max(Math.abs(r - median[0]), Math.abs(g - median[1]), Math.abs(b - median[2]));
    if (distance <= 24) flat++;
    if (distance <= 12) core++;
    const high = Math.max(r, g, b);
    if (high - Math.min(r, g, b) >= 64) {
      accents++;
      for (let c = 0; c < 3; c++) accent[c] += rgba[i + c];
    }
  }
  // Require a tight cluster too, so low-contrast photos keep the blur.
  if (flat * 5 < count * 4 || core * 3 < count * 2) return null;
  if (median.every(c => c <= 32)) {
    const inner = accents * 100 >= count ? accent.map(sum => 38 + Math.floor(sum / accents / 3)) : [64, 66, 72];
    return [inner, [9, 10, 13]];
  }
  if (median.every(c => c >= 224)) return [[130, 124, 116], [44, 42, 41]];
  return [median.map(c => 36 + Math.floor(c / 5) * 2), median.map(c => 8 + Math.floor(c / 10))];
}

const palettes = new WeakMap();
function paletteFor(image) {
  if (!palettes.has(image)) {
    const sample = document.createElement('canvas');
    const scale = 96 / Math.max(image.width, image.height);
    sample.width = Math.max(1, Math.round(image.width * scale));
    sample.height = Math.max(1, Math.round(image.height * scale));
    const ctx = sample.getContext('2d');
    ctx.imageSmoothingQuality = 'high';
    ctx.drawImage(image, 0, 0, sample.width, sample.height);
    palettes.set(image, backgroundPalette(ctx.getImageData(0, 0, sample.width, sample.height).data));
  }
  return palettes.get(image);
}

// Composite the two fits once per slide. Only the upper canvas's opacity
// changes during the fade; the lower canvas is always fully opaque.
function paint(canvas, image) {
  const width = canvas.width = innerWidth;
  const height = canvas.height = innerHeight;
  const context = canvas.getContext("2d", { alpha: false });
  function centered(scale) {
    const w = image.width * scale;
    const h = image.height * scale;
    context.drawImage(image, (width - w) / 2, (height - h) / 2, w, h);
  }
  const palette = paletteFor(image);
  if (palette) {
    const [inner, outer] = palette;
    const size = Math.max(width, height);
    const glow = context.createRadialGradient(width / 2, height / 2, size * 0.24, width / 2, height / 2, size * 0.60);
    // Approximate the native smoothstep with a few gradient stops.
    for (let i = 0; i <= 12; i++) {
      const t = i / 12;
      const weight = t * t * (3 - 2 * t);
      const rgb = inner.map((v, c) => Math.round(v + (outer[c] - v) * weight));
      glow.addColorStop(t, `rgb(${rgb.join(',')})`);
    }
    context.fillStyle = glow;
    context.fillRect(0, 0, width, height);
  } else {
    context.filter = "blur(18px) brightness(35%)";
    centered(Math.max((width + 100) / image.width, (height + 100) / image.height));
    context.filter = "none";
  }
  centered(Math.min(width / image.width, height / image.height));
}

export function artRenderer(overlay, closePanel) {
  const layers = overlay.querySelectorAll("canvas");
  let front = 0;
  let shown = null;
  window.addEventListener("resize", () => {
    if (shown) paint(layers[front], shown.image);
  });
  return ({ mode, current }) => {
    if (!mode) {
      overlay.close();
      shown = null;
      for (const canvas of layers) canvas.width = 0;
      return;
    }
    if (current === shown) return;
    front = shown ? 1 - front : 0;
    shown = current;
    paint(layers[front], current.image);
    layers[1].style.opacity = String(front);
    if (!overlay.open) {
      closePanel();
      overlay.showModal();
    }
  };
}
