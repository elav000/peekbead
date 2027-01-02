const IDLE_MS = 5 * 60 * 1000;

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
    const error = new Error(result?.error ?? "Could not load album covers. Try again.");
    error.status = response.status;
    throw error;
  }
  return response;
}

export function createArtMode({ now = () => performance.now(), random = Math.random, fetch = globalThis.fetch, render, visibilityChanged,
  decode = blob => createImageBitmap(blob) }) {
  let settings;
  let device;
  let idleSince = null;
  let canStart = false;
  let connected = false;
  let session = null;

  function exit() {
    idleSince = canStart ? now() : null;
    if (!session) return;
    const { controller, current, next } = session;
    session = null;
    controller.abort();
    current?.image.close();
    next?.image.close();
    if (current) {
      render({ mode: null, current: null, next: null });
      visibilityChanged?.();
    }
  }

  function activity() {
    if (session?.mode === "automatic" && !session.current) exit();
    idleSince = canStart ? now() : null;
  }

  function sync(snapshot, eligible, online) {
    connected = online;
    const changed = settings?.generation !== snapshot?.artMode?.generation;
    const selectedChanged = device !== snapshot?.selected;
    settings = snapshot?.artMode;
    const state = online && snapshot?.status === "ready" && !snapshot.updatesPaused && snapshot.selected &&
      snapshot.devices.find(item => item.id === snapshot.selected)?.state;
    const automatic = eligible && settings?.available && settings.automatic;
    canStart = automatic && ["idle", "paused"].includes(state);
    if (!canStart) idleSince = null;
    else if (idleSince === null || selectedChanged || changed) idleSince = now();
    device = snapshot?.selected;
    if (changed || !settings?.available) return exit();
    if (session?.mode === "automatic" && (!automatic || state === "playing" ||
        (!session.current && (!canStart || selectedChanged)))) return exit();
    // A local socket loss is different from Jellyfin being unreachable. Hold
    // the visible image, but don't read a new manifest until scope is known.
    if (!online && session) {
      if (session.current) session.controller.abort();
      else exit();
    }
  }

  async function load(run, id) {
    const { signal } = run.controller;
    try {
      const response = await artRequest(fetch, coversUrl(run.generation, id), signal);
      const blob = await response.blob();
      signal.throwIfAborted();
      const image = await decode(blob);
      if (signal.aborted) image.close();
      else return { id, image };
    } catch (error) {
      if (signal.aborted || (error.status && error.status !== 404) || error instanceof TypeError) throw error;
      run.broken.add(id);
    }
    return null;
  }

  // Draw without replacement. Keep the seen set across manifest refreshes so
  // new albums join this cycle and evicted albums cannot finish a preload.
  async function draw(run, ids) {
    const usable = ids.filter(id => !run.broken.has(id));
    let bag = usable.filter(id => !run.seen.has(id));
    if (!bag.length) {
      run.seen.clear();
      bag = usable;
    }
    while (bag.length && !run.controller.signal.aborted) {
      const choices = bag.length > 1 ? bag.filter(id => id !== run.current?.id) : bag;
      const id = choices[Math.floor(random() * choices.length)];
      if (id === run.current?.id) return null;
      const cover = await load(run, id);
      if (cover) return cover;
      bag.splice(bag.indexOf(id), 1);
    }
    return null;
  }

  async function advance(run, pinnedId) {
    run.controller = new AbortController();
    const { signal } = run.controller;
    run.busy = true;
    try {
      const ids = pinnedId ? [pinnedId] : await (await artRequest(fetch, coversUrl(run.generation), signal)).json();
      signal.throwIfAborted();
      const present = new Set(ids);
      for (const id of run.broken) if (!present.has(id)) run.broken.delete(id);
      for (const id of run.seen) if (!present.has(id)) run.seen.delete(id);
      if (run.next && !present.has(run.next.id)) {
        run.next.image.close();
        run.next = null;
      }
      const cover = run.next ?? await draw(run, ids);
      signal.throwIfAborted();
      run.shownAt = now();
      if (!cover) {
        if (present.has(run.current?.id)) return;
        exit();
        return "No usable covers yet. Play music on Jellyfin or choose an album to save its cover.";
      }
      const entering = !run.current;
      run.current?.image.close();
      run.current = cover;
      run.next = null;
      run.seen.add(cover.id);
      render({ mode: run.mode, current: cover, next: null });
      if (entering) visibilityChanged?.();
      if (!pinnedId) {
        run.next = await draw(run, ids);
        if (run.next && !signal.aborted) render({ mode: run.mode, current: cover, next: run.next });
      }
    } catch (error) {
      if (signal.aborted) return;
      if (error.status === 403 || !run.current) exit();
      else run.shownAt = now(); // Keep the last slide during a local service outage.
      return error.message;
    } finally {
      run.busy = false;
    }
  }

  function start(mode, pinnedId, signal) {
    exit();
    if (!connected || !settings?.available) return "Connect to Jellyfin to use Art Mode.";
    const run = { mode, generation: settings.generation, broken: new Set(), seen: new Set() };
    session = run;
    signal?.addEventListener("abort", () => {
      if (session === run && !run.current) exit();
    }, { once: true });
    return advance(run, pinnedId);
  }

  function tick() {
    if (!connected) return;
    if (!session) {
      if (idleSince !== null && now() - idleSince >= IDLE_MS) return start("automatic");
    } else if (!session.busy && session.mode !== "pinned" && now() - session.shownAt >= settings.intervalSeconds * 1000) {
      return advance(session);
    }
  }

  const view = screen => ({ screen, artVisible: Boolean(session?.current) });
  return { sync, activity, view, enterManual: (id, signal) => start(id ? "pinned" : "manual", id, signal), exit, tick };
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
