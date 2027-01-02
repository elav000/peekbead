import test from 'node:test';
import assert from 'node:assert/strict';
import { backgroundPalette, createArtMode } from '../web/art-mode.js';
import { createArtPicker } from '../web/art-picker.js';

test('low-contrast grayscale detail keeps the blur', () => {
  const detail = new Uint8ClampedArray(96 * 96 * 4);
  for (let i = 0; i < 96 * 96; i++) {
    const v = 8 + (i % 96 + 7 * Math.floor(i / 96)) % 48;
    detail.set([v, v, v, 255], i * 4);
  }
  assert.equal(backgroundPalette(detail), null);
});

test('adaptive backgrounds preserve detail and shade solid covers', () => {
  function sample(rgb) {
    const pixels = new Uint8ClampedArray(100 * 50 * 4);
    for (let i = 0; i < pixels.length; i += 4) {
      pixels.set([...rgb(i / 4), 255], i);
    }
    return pixels;
  }
  const ramp = sample(i => Array(3).fill(i % 256));
  assert.equal(backgroundPalette(ramp), null);
  assert.deepEqual(backgroundPalette(sample(() => [255, 255, 255])), [[130, 124, 116], [44, 42, 41]]);
  assert.deepEqual(backgroundPalette(sample(() => [0, 0, 240])), [[36, 36, 132], [8, 8, 32]]);
  const charcoal = [[64, 66, 72], [9, 10, 13]];
  assert.deepEqual(backgroundPalette(sample(() => [0, 0, 0])), charcoal);
  const black = i => i < 250 ? [240, 240, 240] : [i % 10, 4, 7];
  const noisy = sample(i => i === 300 ? [255, 0, 0] : black(i));
  assert.deepEqual(backgroundPalette(noisy), charcoal);
  const accented = sample(i => i >= 4800 ? [240, 24, 12] : black(i));
  assert.deepEqual(backgroundPalette(accented), [[118, 46, 42], [9, 10, 13]]);
  const dimGreen = sample(i => [0, i < 200 ? 90 : 0, 0]);
  assert.deepEqual(backgroundPalette(dimGreen), [[38, 68, 38], [9, 10, 13]]);
});

function snapshot(state = 'idle', changes = {}) {
  return {
    status: 'ready', selected: 'room', devices: [{ id: 'room', state }],
    artMode: { generation: 'alpha', available: true, automatic: true, intervalSeconds: 30, maxAgeDays: 90 },
    ...changes,
  };
}

function display(ids = ['a'], decode = async () => ({ close() {} })) {
  let time = 0;
  const renders = [];
  const requests = [];
  const model = {
    ids, renders, requests, generation: 'alpha',
    advance(ms) { time += ms; },
    get mode() { return renders.at(-1)?.mode ?? null; },
    get id() { return renders.at(-1)?.current?.id; },
  };
  const frame = createArtMode({
    now: () => time, random: () => 0, render: state => renders.push(state), decode,
    async fetch(url) {
      requests.push(url);
      const { pathname, searchParams } = new URL(url, 'http://localhost');
      const expected = searchParams.get('generation');
      if (model.deny || (expected !== null && expected !== model.generation)) return new Response(null, { status: 403 });
      if (pathname === '/api/art-mode/covers') return Response.json(model.ids);
      const id = pathname.split('/').at(-1);
      if (!model.ids.includes(id)) return new Response(null, { status: 404 });
      return new Response(id);
    },
  });
  model.frame = frame;
  model.sync = (state, changes, eligible = true, online = true) => frame.sync(snapshot(state, changes), eligible, online);
  model.tick = async ms => { model.advance(ms); await frame.tick(); };
  model.sync();
  return model;
}

test('automatic starts only after five continuous minutes of idle or paused playback', async () => {
  for (const state of ['idle', 'paused']) {
    const d = display();
    d.sync(state);
    const modeAt = async time => { await d.tick(time - previous); previous = time; return d.mode; };
    let previous = 0;
    assert.equal(await modeAt(299999), null);
    assert.equal(await modeAt(300000), 'automatic');
    d.frame.exit();
    assert.equal(await modeAt(599999), null);
    assert.equal(await modeAt(600000), 'automatic');
  }
});

test('playing, unknown, offline, disabled, settings, Services and suspended polling interrupt idle', async () => {
  for (const args of [
    ['playing'], ['unknown'], ['offline'], ['stale'], ['ambiguous'], ['idle', { selected: null }],
    ['idle', { updatesPaused: true }], ['idle', { status: 'unavailable' }], ['idle', {}, false],
    ['idle', {}, true, false], ['idle', { artMode: { ...snapshot().artMode, automatic: false } }],
  ]) {
    const d = display();
    d.advance(299999);
    d.sync(...args);
    await d.tick(300000);
    assert.equal(d.requests.length, 0);
    d.sync();
    await d.tick(299999);
    assert.equal(d.mode, null);
    await d.tick(1);
    assert.equal(d.mode, 'automatic');
  }
});

test('interaction and device changes restart idle; playback dismisses only automatic', async () => {
  const d = display();
  d.advance(299999);
  d.frame.activity();
  await d.tick(299999);
  assert.equal(d.mode, null);
  d.sync('idle', { selected: 'other', devices: [{ id: 'other', state: 'idle' }] });
  await d.tick(1);
  assert.equal(d.mode, null);
  await d.tick(299999);
  d.sync('offline', { status: 'unavailable' });
  assert.equal(d.mode, 'automatic');
  d.sync('playing');
  assert.equal(d.mode, null);
  d.sync('idle', { status: 'unavailable' }, false);
  await d.frame.enterManual();
  d.sync('playing');
  assert.equal(d.mode, 'manual');
});

test('automatic does not cover a newly ineligible screen or persist after disabling', async () => {
  const d = display();
  await d.tick(300000);
  d.sync('idle', {}, false);
  assert.equal(d.mode, null);
  d.sync();
  await d.tick(300000);
  assert.equal(d.mode, 'automatic');
  d.sync('idle', { artMode: { ...snapshot().artMode, automatic: false } });
  assert.equal(d.mode, null);
});

test('no covers skip auto and explain manual entry; single usable slide stays still until removed', async () => {
  const d = display([], async blob => {
    if (await blob.text() === 'broken') throw Error('bad JPEG');
    return { close() {} };
  });
  await d.tick(300000);
  assert.equal(d.mode, null);
  assert.match(await d.frame.enterManual(), /play|choose/i);
  d.ids = ['broken'];
  assert.match(await d.frame.enterManual(), /cover/i);
  assert.equal(d.mode, null);
  d.ids = ['broken', 'good'];
  await d.frame.enterManual();
  assert.equal(d.id, 'good');
  const count = d.renders.length;
  await d.tick(30000);
  assert.equal(d.renders.length, count);
  d.ids = [];
  await d.tick(30000);
  assert.equal(d.mode, null);
});

test('preloads a shuffled cycle without repeating across the boundary; refreshes membership', async () => {
  const d = display(['a', 'b', 'c']);
  await d.frame.enterManual();
  assert.equal(d.requests.length, 3); // manifest, current and preload
  const cycle = [d.id];
  await d.tick(29999);
  assert.equal(d.id, cycle[0]);
  await d.tick(1);
  cycle.push(d.id);
  await d.tick(30000);
  cycle.push(d.id);
  assert.equal(new Set(cycle).size, 3);
  await d.tick(30000);
  assert.notEqual(d.id, cycle.at(-1));
  d.ids = ['replacement'];
  await d.tick(30000);
  assert.equal(d.id, 'replacement');
  d.deny = true;
  await d.tick(30000);
  assert.equal(d.mode, null);
});

test('a replacement manifest before its WebSocket snapshot cannot cross into the old slideshow', async () => {
  const d = display(['old', 'preloaded']);
  await d.frame.enterManual();
  assert.equal(d.id, 'old');
  d.ids = ['replacement'];
  d.generation = 'beta';
  await d.tick(30000);
  assert.equal(d.mode, null);
  assert.deepEqual(d.requests, [
    '/api/art-mode/covers?generation=alpha',
    '/api/art-mode/covers/old?generation=alpha',
    '/api/art-mode/covers/preloaded?generation=alpha',
    '/api/art-mode/covers?generation=alpha',
  ]);
  d.sync('idle', { artMode: { ...snapshot().artMode, generation: d.generation } });
  await d.frame.enterManual('replacement');
  assert.equal(d.id, 'replacement');
  assert.equal(d.requests.at(-1), '/api/art-mode/covers/replacement?generation=beta');
});

test('picker scopes both the manifest and thumbnails to the opaque snapshot generation', async () => {
  const urls = [];
  const picker = createArtPicker({ show() {}, fetch: async url => { urls.push(url); return Response.json(['saved']); } });
  picker.sync({ available: true, generation: 'scope +/&' });
  await picker.browse();
  assert.deepEqual(urls, ['/api/art-mode/covers?generation=scope%20%2B%2F%26']);
  assert.equal(picker.thumbnailUrl('saved'), '/api/art-mode/covers/saved/thumbnail?generation=scope%20%2B%2F%26');
});

test('late image after exit, activity during auto entry or generation replacement cannot render', async () => {
  for (const interrupt of [d => d.frame.exit(), d => d.frame.activity(),
    d => d.sync('idle', { selected: 'other', devices: [{ id: 'other', state: 'paused' }] }),
    d => d.sync('idle', { artMode: { ...snapshot().artMode, generation: 'beta' } })]) {
    const loading = Promise.withResolvers();
    const image = Promise.withResolvers();
    const d = display(['a'], () => { loading.resolve(); return image.promise; });
    const pending = d.tick(300000);
    await loading.promise;
    interrupt(d);
    const countAtExit = d.renders.length;
    let closed = false;
    image.resolve({ close() { closed = true; } });
    await pending;
    const renderCountAfterLateLoad = d.renders.length;
    assert.equal(renderCountAfterLateLoad, countAtExit);
    assert.equal(d.mode, null);
    assert.ok(closed);
  }
});

test('a late preload is released after exit without rendering or overwriting a newer pin', async () => {
  const preload = Promise.withResolvers();
  const started = Promise.withResolvers();
  const released = [];
  const d = display(['first', 'second', 'pin'], async blob => {
    const id = await blob.text();
    if (id === 'second') { started.resolve(); await preload.promise; }
    return { close() { released.push(id); } };
  });
  const entering = d.frame.enterManual();
  await started.promise;
  assert.equal(d.id, 'first');
  d.frame.exit();
  await d.frame.enterManual('pin');
  const countAtExit = d.renders.length;
  preload.resolve();
  await entering;
  const renderCountAfterLateLoad = d.renders.length;
  assert.equal(renderCountAfterLateLoad, countAtExit);
  assert.equal(d.id, 'pin');
  assert.deepEqual(released, ['first', 'second']);
});

test('Jellyfin outage still rotates; lost local subscription holds until a fresh generation check', async () => {
  const d = display(['a', 'b']);
  d.sync('offline', { status: 'unavailable' });
  await d.frame.enterManual();
  await d.tick(30000);
  assert.equal(d.id, 'b');
  d.sync('offline', {}, true, false);
  const count = d.requests.length;
  d.ids = ['new-account'];
  await d.tick(30000);
  assert.equal(d.requests.length, count);
  assert.equal(d.id, 'b');
  d.sync('idle', { artMode: { ...snapshot().artMode, generation: 'beta' } });
  assert.equal(d.mode, null);
});

test('pinned_stays through playback, expiry and offline; denial and replacement clear it', async () => {
  for (const change of [{ available: false }, { generation: 'beta' }]) {
    const selectedId = 'chosen';
    const d = display([selectedId, 'other']);
    await d.frame.enterManual(selectedId);
    d.ids = [];
    d.sync('playing');
    await d.tick(300000);
    d.sync('offline', { status: 'unavailable' });
    const idAfterPlaybackAndTick = d.id;
    assert.equal(idAfterPlaybackAndTick, selectedId);
    assert.equal(d.requests.length, 1);
    d.sync('idle', { artMode: { ...snapshot().artMode, ...change } });
    assert.equal(d.mode, null);
  }
});

test('the grid and manual slideshow surface a cache storage error instead of empty guidance', async () => {
  const error = 'Check display storage.';
  const fetch = async () => Response.json({ error }, { status: 500 });
  const frame = createArtMode({ fetch, render: () => assert.fail('storage failure cannot open a frame') });
  frame.sync(snapshot(), true, true);
  assert.equal(await frame.enterManual(), error);
  const updates = [];
  const picker = createArtPicker({ frame, fetch, show: value => updates.push(value) });
  picker.sync(snapshot().artMode);
  await picker.browse();
  assert.deepEqual(updates.at(-1), { message: error });
});

test('cancel while loading a cached pin aborts its decode and never displays a late image', async () => {
  const image = Promise.withResolvers();
  const started = Promise.withResolvers();
  const d = display(['cached'], () => { started.resolve(); return image.promise; });
  const picker = createArtPicker({ frame: d.frame, show() {}, fetch: () => assert.fail('local pins need no import') });
  picker.sync(snapshot().artMode);
  const entry = picker.display('cached');
  await started.promise;
  picker.cancel();
  image.resolve({ close() {} });
  await entry;
  assert.equal(d.renders.length, 0);
});

test('cancel or switch accounts mid-search and mid-pin discards results and cannot open a frame', async () => {
  for (const cancel of [picker => picker.cancel(), picker => picker.sync({ ...snapshot().artMode, generation: 'beta' }),
    picker => picker.sync({ ...snapshot().artMode, available: false })]) {
    for (const action of ['search', 'pin']) {
      const d = display();
      const updates = [];
      const response = Promise.withResolvers();
      const picker = createArtPicker({ frame: d.frame, show: value => updates.push(value), fetch: (url, options) => {
        assert.equal(url, `/api/art-${action}`);
        assert.deepEqual(JSON.parse(options.body), action === 'search' ? { query: 'Title', generation: 'alpha' } : { id: 'current', generation: 'alpha' });
        return response.promise;
      } });
      picker.sync(snapshot().artMode);
      const pending = action === 'search' ? picker.search(' Title ') : picker.pin('current');
      cancel(picker);
      const count = updates.length;
      response.resolve(Response.json({ albums: [{ id: 'old' }], id: 'a' }));
      await pending;
      assert.equal(updates.length, count);
      assert.equal(d.mode, null);
      assert.equal(d.requests.length, 0);
    }
  }
});

const levels = { normal: 40, artEnabled: false, art: 50, nightEnabled: false, night: 15, start: '22:00', end: '07:00' };
const library = { automatic: true, collectPlaying: true, switchRevision: 0, count: 12, bytes: 32000000, limitBytes: 2000000000,
  lastSync: 1750000000, state: 'partial', processed: 14, total: 20, failed: 2 };

async function settingsFixture(send) {
  const { touchSettings } = await import('../web/touch-settings.js');
  const fields = new Map();
  const find = id => {
    if (!fields.has(id)) fields.set(id, {});
    return fields.get(id);
  };
  const settings = touchSettings(send, find);
  const sync = changes => settings.sync(snapshot('paused', {
    brightness: { ...levels, effective: 40, error: null }, artLibrary: library, ...changes,
  }));
  sync();
  return { find, sync, settings };
}

test('Artwork Library: independent switches, progress and generation-bound clear confirmation', async () => {
  const requests = [];
  const { find, sync } = await settingsFixture((endpoint, payload) => { requests.push([endpoint, payload]); return true; });
  assert.match(find('#library-progress').textContent, /Partial.*14.*20.*2/);
  assert.match(find('#library-storage').textContent, /12.*32.*2 GB/);
  await find('#library-auto').onclick();
  await find('#library-sync').onclick();
  assert.deepEqual(requests, [
    ['art-library', { action: 'setSwitch', generation: 'alpha', name: 'automatic', enabled: false }],
    ['art-library', { action: 'sync', generation: 'alpha' }],
  ]);
  find('#library-clear').onclick();
  const clearRequestsBeforeConfirmation = requests.filter(([, r]) => r.action === 'clear').length;
  assert.equal(clearRequestsBeforeConfirmation, 0);
  assert.equal(find('#library-confirmation').hidden, false);
  sync({ artMode: { available: true, generation: 'other' } });
  assert.equal(find('#library-confirmation').hidden, true);
  find('#library-clear').onclick();
  await find('#library-confirm').onclick();
  assert.deepEqual(requests.at(-1), ['art-library', { action: 'clear', generation: 'other' }]);
  sync({ artMode: { available: false } });
  assert.equal(find('#library-controls').hidden, true);
});

test('Artwork Library keeps both saved switches across delayed and coalesced snapshots', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const sent = [];
  const { find, sync } = await settingsFixture(async (_, payload) => {
    sent.push(payload);
    return { ok: true, switchRevision: sent.length, automatic: false, collectPlaying: sent.length === 1 };
  });
  const automatic = find('#library-auto');
  const playing = find('#library-playing');
  await automatic.onclick();
  sync(); // An older snapshot with both on, not an acknowledgement.
  t.mock.timers.tick(5000);
  assert.equal(automatic.ariaPressed, 'false');
  assert.equal(playing.disabled, false);
  await playing.onclick();
  assert.deepEqual(sent[1], { action: 'setSwitch', generation: 'alpha', name: 'collectPlaying', enabled: false });
  sync({ artLibrary: { ...library, switchRevision: 1, automatic: false } }); // Just the first write.
  t.mock.timers.tick(5000);
  assert.equal(playing.ariaPressed, 'false');
  assert.equal(automatic.ariaPressed, 'false');
  sync({ artLibrary: { ...library, switchRevision: 3 } }); // A coalesced external edit supersedes both.
  assert.equal(playing.ariaPressed, 'true');
  assert.equal(automatic.ariaPressed, 'true');
  sync({ artMode: { available: true, generation: 'other' }, artLibrary: { ...library, collectPlaying: false } });
  assert.equal(playing.ariaPressed, 'false');
});

test('a newer library snapshot wins over a delayed HTTP response', async () => {
  const response = Promise.withResolvers();
  const { find, sync } = await settingsFixture(() => response.promise);
  const waiting = find('#library-auto').onclick();
  sync({ artLibrary: { ...library, switchRevision: 2, collectPlaying: false } });
  response.resolve({ ok: true, switchRevision: 1, automatic: false, collectPlaying: true });
  await waiting;
  assert.equal(find('#library-auto').ariaPressed, 'true');
  assert.equal(find('#library-playing').ariaPressed, 'false');
});

test('Artwork Library ignores failed and old-generation switch responses', async () => {
  const response = Promise.withResolvers();
  const sent = [];
  const { find, sync } = await settingsFixture(async (_, payload) => {
    sent.push(payload);
    return sent.length === 1 ? response.promise : false;
  });
  const waiting = find('#library-auto').onclick();
  sync({ artMode: { available: true, generation: 'other' } });
  response.resolve({ ok: true, switchRevision: 1, automatic: false, collectPlaying: true });
  await waiting;
  assert.equal(find('#library-auto').ariaPressed, 'true');
  await find('#library-playing').onclick();
  assert.deepEqual(sent[1], { action: 'setSwitch', generation: 'other', name: 'collectPlaying', enabled: false });
  assert.equal(find('#library-playing').ariaPressed, 'true');
});

test('Display: unsupported hidden, normal works alone, edits survive in-flight snapshots and round-trip', async () => {
  const sent = [];
  const first = Promise.withResolvers();
  const { find, sync } = await settingsFixture(async (endpoint, payload) => {
    assert.equal(endpoint, 'brightness');
    sent.push(payload);
    if (sent.length === 1) await first.promise;
    return true;
  });
  sync({ brightness: null });
  assert.equal(find('#display-settings-button').hidden, true);
  sync();
  assert.equal(find('#display-settings-button').hidden, false);
  assert.equal(Number(find('#normal').value), 40);
  const saving = find('#preset-25').onclick();
  assert.deepEqual(sent, [{ normal: 25 }]);
  find('#start-hour-plus').onclick();
  find('#end-minute-minus').onclick();
  find('#art-enabled').onclick();
  find('#night-enabled').onclick();
  sync({ brightness: { ...levels, art: 80, effective: 40, error: null } });
  assert.equal(Number(find('#normal').value), 25);
  first.resolve();
  await saving;
  assert.deepEqual(sent.at(-1), { artEnabled: true, nightEnabled: true, start: '23:00', end: '07:59' });
  assert.equal(sent.length, 2);
});

test('pinned and automatic visibility transitions, reconnect and exit preserve screen', async () => {
  for (const screen of ['services', 'jellyfin']) {
    const views = [];
    const report = () => views.push(frame.view(screen));
    const frame = createArtMode({ render() {}, visibilityChanged: report, now: () => time,
      fetch: async () => Response.json(['pin']), decode: async () => ({ close() {} }) });
    let time = 0;
    frame.sync(snapshot(), true, true);
    report();
    if (screen === 'services') await frame.enterManual('pin');
    else { time = 300000; await frame.tick(); }
    frame.sync(snapshot(), true, false);
    report(); // onopen before the next snapshot
    frame.exit();
    assert.deepEqual(views, [false, true, true, false].map(artVisible => ({ screen, artVisible })));
  }
});

test('an equal night schedule stays a draft across snapshots and can be corrected by touch', async () => {
  const sent = [];
  const { find, sync } = await settingsFixture(async (_, payload) => { sent.push(payload); return true; });
  const brightness = { ...levels, start: '06:00', effective: 40, error: null };
  sync({ brightness });
  await find('#start-hour-plus').onclick();
  sync({ brightness });
  assert.equal(find('#schedule-error').hidden, false);
  assert.equal(sent.length, 0);
  await find('#start-minute-plus').onclick();
  assert.deepEqual(sent, [{ start: '07:01' }]);
  find('#normal').value = '5';
  await find('#normal').oninput();
  assert.deepEqual(sent.at(-1), { normal: 5 });
});

test('a failed brightness save rolls back only the failed draft and shows hardware errors', async () => {
  const { find, sync } = await settingsFixture(async () => false);
  await find('#preset-100').onclick();
  assert.equal(Number(find('#normal').value), 40);
  sync({ brightness: { ...levels, effective: 40, error: 'Hardware unavailable' } });
  assert.equal(find('#brightness-status').textContent, 'Hardware unavailable');
});
