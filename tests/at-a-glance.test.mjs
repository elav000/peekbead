import test from 'node:test';
import assert from 'node:assert/strict';
import { createArtMode } from '../web/art-mode.js';
import { dashboardSettings, glanceReadings } from '../web/at-a-glance.js';

test.beforeEach(t => t.mock.timers.enable({ apis: ['setTimeout'] }));

const ok = () => new Response(null, { status: 204 });
const error = status => Response.json({ error: `Service error ${status}` }, { status });
function fixture(ids = [], source = 'local', intervalSeconds = 180) {
  const d = {
    ids, time: 0, wallOffset: 0, views: [], art: [], requests: [], closed: [],
    snapshot: {
      status: 'ready', selected: 'room', devices: [{ id: 'room', state: 'paused' }],
      artMode: { idleMode: 'glance', automatic: false, available: false, generation: 'album', intervalSeconds, maxAgeDays: 90 },
      atAGlance: { slideshow: true, secondHand: false, source, generation: 'photo +', libraryId: 'photos', folder: '/example' },
    },
    get visible() { return this.views.at(-1)?.visible ?? false; },
    get id() { return this.views.at(-1)?.current?.id; },
    sync(changes, eligible = true, online = true) {
      return this.frame.sync({ ...this.snapshot, ...changes }, eligible, online);
    },
    change(options) {
      Object.assign(this.snapshot, { atAGlance: { ...this.snapshot.atAGlance, ...options } });
      return this.sync();
    },
    tick(ms) { this.time += ms; return this.frame.tick(); },
  };
  d.frame = createArtMode({
    now: () => d.time, accessNow: () => d.time + d.wallOffset, random: () => 0,
    renderGlance: view => d.views.push(view), render: view => d.art.push(view),
    async fetch(url, { signal, cache }) {
      d.requests.push({ url, signal, cache });
      if (d.respond) {
        const result = await d.respond(url);
        if (result) return result;
      }
      if (url.endsWith('&validate=1')) return ok();
      const path = url.split('?')[0];
      if (['/api/photos', '/api/art-mode/covers'].includes(path)) return Response.json(d.ids);
      const id = decodeURIComponent(path.split('/').at(-1));
      return d.ids.includes(id) ? new Response(id) : error(404);
    },
    async decode(blob) {
      const id = await blob.text();
      await d.decoding?.(id);
      return { close() { d.closed.push(id); } };
    },
  });
  d.sync();
  return d;
}
const playing = { devices: [{ id: 'room', state: 'playing' }] };

test('five minutes idle opens clock and weather even with an empty folder and no covers; play exits', async () => {
  const d = fixture();
  d.snapshot.devices[0].state = 'idle';
  d.sync();
  await d.tick(299999);
  assert.equal(d.visible, false);
  await d.tick(1);
  assert.equal(d.visible, true);
  assert.equal(d.id, undefined);
  assert.match(d.frame.issue(), /empty|no photos/i);
  assert.deepEqual(d.frame.view('jellyfin'), { screen: 'jellyfin', artVisible: false });
  d.ids = ['new'];
  await d.tick(179999);
  assert.equal(d.id, undefined);
  await d.tick(1);
  assert.equal(d.id, 'new');
  d.sync(playing);
  assert.equal(d.visible, false);
  assert.deepEqual(d.closed, ['new']);
});

test('activity, reporting, polling, eligibility and destination changes reset one idle timer', async () => {
  for (const interrupt of [d => d.frame.activity(), d => d.sync(playing), d => d.sync({ selected: null }),
    d => d.sync({ devices: [{ id: 'room', state: 'offline' }] }), d => d.sync({ updatesPaused: true }),
    d => d.sync({ status: 'unconfigured' }), d => d.sync({}, false), d => d.sync({}, true, false),
    d => d.sync({ artMode: { ...d.snapshot.artMode, idleMode: 'off', automatic: true } })]) {
    const d = fixture();
    await d.tick(299999);
    interrupt(d);
    d.sync();
    await d.tick(299999);
    assert.equal(d.visible, false);
    await d.tick(1);
    assert.equal(d.visible, true);
    d.sync({}, false);
    assert.equal(d.visible, false);
  }
  const d = fixture(['cover']);
  d.sync({ artMode: { ...d.snapshot.artMode, idleMode: 'art', available: true } });
  await d.tick(300000);
  assert.equal(d.art.at(-1).current.id, 'cover');
  assert.equal(d.visible, false);
});

test('manual clock survives play and does not require a configured server or enable slideshow requests', async () => {
  const d = fixture();
  d.change({ slideshow: false });
  d.sync({ status: 'unconfigured', selected: null }, false);
  await d.frame.enterGlance();
  d.sync(playing);
  await d.tick(360000);
  assert.equal(d.visible, true);
  assert.equal(d.requests.length, 0);
  d.frame.exit();
  d.sync();
  await d.tick(299999);
  assert.equal(d.visible, false);
});

test('skip broken media, retry all-broken next interval, hold one, and relist for new files', async () => {
  const d = fixture(['bad', 'broken']);
  d.respond = url => url.includes('/bad?') && error(422);
  d.decoding = id => { if (id === 'broken') throw Error('decode failed'); };
  await d.frame.enterGlance();
  assert.match(d.frame.issue(), /unreadable|no usable|could not read/i);
  assert.equal(d.visible, true);
  d.ids.push('works');
  await d.tick(180000);
  assert.equal(d.id, 'works');
  assert.equal(d.frame.issue(), '');
  await d.tick(180000);
  assert.equal(d.requests.filter(r => r.url.includes('/works?')).length, 1);
  d.ids.push('new');
  await d.tick(180000);
  assert.equal(d.id, 'new');
  d.ids = [];
  await d.tick(180000);
  assert.equal(d.id, undefined);
  assert.equal(d.visible, true);
});

for (const source of ['local', 'covers']) {
  test(`${source} dashboard manifest failure releases both slides and retries at the next interval`, async () => {
    for (const failure of [422, 502, 'offline']) {
      const d = fixture(['a', 'b'], source);
      d.snapshot.artMode.available = true;
      d.sync();
      await d.frame.enterGlance();
      assert.equal(d.id, 'a');
      d.respond = () => {
        if (failure === 'offline') throw new TypeError('offline');
        return error(failure);
      };
      await d.tick(180000);
      assert.equal(d.visible, true);
      assert.equal(d.id, undefined);
      assert.deepEqual(d.closed, ['a', 'b']);
      assert.match(d.frame.issue(), /Service error|offline/);
      const count = d.requests.length;
      d.respond = null;
      d.ids = ['replacement'];
      await d.tick(179999);
      assert.equal(d.requests.length, count);
      await d.tick(1);
      assert.equal(d.id, 'replacement');
      assert.equal(d.frame.issue(), '');
    }
  });
}

test('transient manifest failure preserves fullscreen Art Mode and unexpired Jellyfin photos', async () => {
  const art = fixture(['a', 'b'], 'covers');
  art.snapshot.artMode.available = true;
  art.sync();
  await art.frame.enterManual();
  art.respond = () => error(502);
  await art.tick(180000);
  assert.equal(art.art.at(-1).current.id, 'a');
  assert.deepEqual(art.closed, []);

  const photos = fixture(['a', 'b'], 'jellyfin');
  await photos.frame.enterGlance();
  await photos.tick(180000);
  await photos.tick(2000);
  photos.respond = () => error(502);
  await photos.tick(178000);
  assert.match(photos.requests.at(-1).url, /^\/api\/photos\?/);
  assert.equal(photos.id, 'b');
  await photos.tick(120000);
  assert.equal(photos.id, undefined);
  assert.deepEqual(photos.closed, ['a', 'b', 'a']);
});

test('one scoped preload; second hand leaves rotation alone; generation, layout and source clear both frames', async () => {
  const d = fixture(['a', 'b', 'c']);
  await d.frame.enterGlance();
  await d.change({ secondHand: true });
  assert.deepEqual(d.requests.map(r => r.url), [
    '/api/photos?generation=photo%20%2B', '/api/photos/a?generation=photo%20%2B', '/api/photos/b?generation=photo%20%2B',
  ]);
  assert.ok(d.requests.every(r => r.cache === 'no-store'));
  assert.equal(d.id, 'a');
  await d.tick(180000);
  assert.equal(d.id, 'b');
  assert.equal(d.requests.length, 4, 'no third photo while two layers fade');
  await d.tick(2000);
  assert.ok(d.requests.at(-1).url.includes('/c?'));
  d.snapshot.artMode.available = true;
  const replacement = d.change({ source: 'covers', generation: 'replacement' });
  assert.equal(d.id, undefined);
  assert.equal(d.visible, true);
  assert.deepEqual(d.closed, ['a', 'b', 'c']);
  await replacement;
  assert.equal(d.id, 'a');
  assert.equal(d.requests.at(-1).url, '/api/art-mode/covers/b?generation=album');
  assert.equal(d.frame.view('jellyfin').artVisible, false);
  await d.change({ slideshow: false, generation: 'off' });
  assert.equal(d.id, undefined);
  assert.equal(d.visible, true);
  assert.deepEqual(d.closed.slice(-2), ['a', 'b']);
});

test('playback, dismissal and a new library abort pending decodes; late replies cannot reopen a photo', async () => {
  for (const stop of [d => d.sync(playing), d => d.frame.exit(), d => d.change({ generation: 'new', libraryId: 'new' })]) {
    const d = fixture(['a', 'b'], 'jellyfin');
    const started = Promise.withResolvers();
    const release = Promise.withResolvers();
    d.decoding = id => { if (id === 'b') { started.resolve(); return release.promise; } };
    const entering = d.tick(300000);
    assert.equal(d.visible, true);
    await started.promise;
    const signal = d.requests.at(-1).signal;
    d.ids = ['other'];
    await stop(d);
    assert.ok(signal.aborted);
    const count = d.views.length;
    release.resolve();
    await entering;
    assert.equal(d.views.length, count);
    assert.ok(d.closed.includes('b'));
    assert.equal(d.id, d.visible ? 'other' : undefined);
  }
});

test('Jellyfin lists on entry and shuffle exhaustion, validating preloads without relisting each slide', async () => {
  const d = fixture(['a', 'bad', 'b', 'c'], 'jellyfin', 5);
  d.respond = url => url.includes('/bad?') && error(422);
  const listings = () => d.requests.filter(r => r.url.startsWith('/api/photos?')).length;
  await d.frame.enterGlance();
  assert.equal(d.id, 'a');
  for (const [i, id] of ['b', 'c', 'a', 'b', 'c', 'a'].entries()) {
    await d.tick(5000 - (i ? 2000 : 0));
    assert.equal(d.id, id);
    assert.equal(listings(), 1 + Math.floor((i + 1) / 3));
    assert.equal(d.requests.at(-1).url, `/api/photos/${id}?generation=photo%20%2B&validate=1`);
    await d.tick(2000);
  }
  d.frame.exit();
  d.ids = ['replacement'];
  await d.frame.enterGlance();
  assert.equal(listings(), 4);
  assert.equal(d.id, 'replacement');
});

test('a missing but authorized Jellyfin primary cannot clear the only good photo', async () => {
  for (const ids of [['good', 'missing'], ['missing', 'good']]) {
    const d = fixture(ids, 'jellyfin', 5);
    d.respond = url => url.includes('/missing?') && error(422);
    await d.frame.enterGlance();
    assert.equal(d.id, 'good');
    await d.tick(5000);
    assert.equal(d.id, 'good');
    assert.deepEqual(d.closed, []);
    assert.equal(d.requests.filter(r => r.url.startsWith('/api/photos?')).length, 2);
  }
});

test('denial during preload or validation clears both photos; never show an unverified preload', async () => {
  for (const status of [401, 403, 404, 409, 502, 'offline']) {
    for (const validation of [true, false]) {
      const d = fixture(['a', 'b'], 'jellyfin');
      d.respond = url => {
        if (url.includes('/b?') && url.includes('validate=1') === validation) {
          if (status === 'offline') throw new TypeError('offline');
          return error(status);
        }
      };
      await d.frame.enterGlance();
      if (validation) {
        await d.tick(180000);
        assert.equal(d.requests.at(-1).url, '/api/photos/b?generation=photo%20%2B&validate=1');
      }
      assert.equal(d.visible, true);
      assert.ok(!d.views.some(v => v.current?.id === 'b'));
      if (status < 500) {
        assert.equal(d.id, undefined);
        assert.ok(d.closed.includes('a'));
        if (validation) assert.ok(d.closed.includes('b'));
      }
    }
  }
});

test('renewal clears a recovered Jellyfin source error even when the same photo stays on screen', async () => {
  const d = fixture(['a'], 'jellyfin');
  await d.frame.enterGlance();
  d.respond = () => error(502);
  await d.tick(180000);
  assert.match(d.frame.issue(), /502/);
  d.respond = () => error(503);
  await d.tick(60000);
  assert.match(d.frame.issue(), /503/);
  d.respond = null;
  await d.tick(15000);
  assert.equal(d.frame.issue(), '');
  assert.equal(d.id, 'a');
  assert.deepEqual(d.closed, []);
});

test('one Jellyfin photo reauthorizes before five minutes independently of hung rotation; denial clears it', async () => {
  const d = fixture(['a'], 'jellyfin');
  await d.frame.enterGlance();
  const hanging = Promise.withResolvers();
  d.respond = url => url.includes('validate=1') ? error(403) : hanging.promise;
  const rotate = d.tick(180000);
  await d.tick(119999);
  assert.equal(d.requests.at(-1).url, '/api/photos/a?generation=photo%20%2B&validate=1');
  assert.equal(d.id, undefined);
  hanging.resolve(Response.json(['a']));
  await rotate;
  assert.equal(d.id, undefined);
});

test('hard access deadline holds with hung validation, 5xx or a lost socket; stale success is discarded', async () => {
  for (const failure of ['hung', '5xx', 'socket']) {
    const d = fixture(['a'], 'jellyfin', 3600);
    await d.frame.enterGlance();
    const hanging = Promise.withResolvers();
    d.respond = () => failure === 'hung' ? hanging.promise : error(502);
    if (failure === 'socket') d.sync({}, true, false);
    const checking = d.tick(299999);
    assert.equal(d.id, 'a');
    if (failure !== 'socket') assert.match(d.requests.at(-1).url, /validate=1/);
    await d.tick(1);
    assert.equal(d.id, undefined);
    assert.equal(d.visible, true);
    hanging.resolve(ok());
    await checking;
    assert.equal(d.id, undefined);
  }
});

test('dashboard uses partial details, not stale player readings, and formats zero, units and AQI independently', () => {
  const weather = { location: { label: 'Long test city' }, unit: 'C', status: 'stale', observation: { temperature: 91 },
    details: { temperature: -12, high: null, low: -20, code: 2, wind: 0, precip: 0, precipHours: 4,
      feelsLike: 0, aqi: 32, stale: false, aqiStale: true } };
  assert.deepEqual(glanceReadings(weather), { place: 'Long test city', temperature: '-12°', high: '—', low: '-20°',
    condition: 'Partly cloudy', precip: '0%', wind: '0 km/h', feelsLike: '0°', aqi: '32 · Good',
    category: 'good', stale: false, aqiStale: true });
  const partial = glanceReadings({ ...weather, unit: 'F', details: { wind: 13, precip: 35, precipHours: 4, stale: true } });
  assert.equal(partial.temperature, '—');
  assert.equal(partial.condition, '—');
  assert.equal(partial.precip, '35% in 4h');
  assert.equal(partial.wind, '13 mph');
  assert.equal(partial.aqi, '—');
  assert.equal(partial.stale, true);
  assert.equal(glanceReadings({ ...weather, details: null }).temperature, '—');
  assert.equal(glanceReadings({ location: null }), null);
  for (const [aqi, label] of [[0, 'Good'], [51, 'Moderate'], [101, 'Unhealthy for sensitive groups'],
    [151, 'Unhealthy'], [201, 'Very unhealthy'], [301, 'Hazardous']]) {
    assert.equal(glanceReadings({ ...weather, details: { aqi } }).aqi, `${aqi} · ${label}`);
  }
});

function settingsFields() {
  const fields = new Map();
  function find(id) {
    if (!fields.has(id)) fields.set(id, { replaceChildren(...children) { this.children = children; }, append(child) { this.children.push(child); } });
    return fields.get(id);
  }
  return find;
}

test('dashboard settings keep drafts across polls, send only writable fields and reject old library replies', async () => {
  const find = settingsFields();
  const sent = [], requests = [];
  const response = Promise.withResolvers();
  const d = fixture();
  const settings = dashboardSettings({ find, option: (name, id) => ({ name, id }), issue: () => '',
    send: async (...args) => { sent.push(args); return true; }, backPanel() {},
    fetch: async (url, { signal }) => {
      requests.push({ url, signal });
      if (url.includes('libraries')) return Response.json(await response.promise);
      return Response.json([]);
    } });
  await settings.sync(d.snapshot);
  assert.match(find('#photo-folder').textContent, /\/example/);
  assert.match(find('#photo-status').textContent, /empty|no photos/i);
  const source = find('#slide-source');
  source.value = 'jellyfin';
  const pending = source.onchange();
  const request = requests.at(-1);
  assert.equal(request.url, '/api/photos/libraries?generation=photo%20%2B');
  await settings.sync({ ...d.snapshot, atAGlance: { ...d.snapshot.atAGlance, generation: 'new', libraryId: '' } });
  assert.equal(request.signal.aborted, true);
  response.resolve([{ id: 'one', name: 'One' }]);
  await pending;
  assert.equal(find('#photo-library').children.some(o => o.id === 'one'), false);
  await settings.sync(d.snapshot);
  source.value = 'jellyfin';
  await source.onchange();
  assert.ok(find('#photo-library').children.some(o => o.id === 'one'));
  find('#photo-library').value = 'one';
  find('#second-hand').checked = true;
  await settings.sync({ ...d.snapshot });
  await find('#dashboard-form').onsubmit({ preventDefault() {} });
  assert.deepEqual(sent, [['at-a-glance', { generation: 'photo +', libraryId: 'one', source: 'jellyfin',
    slideshow: true, secondHand: true }]]);
});

test('automatic dashboard leaves setup or suspended reporting uncovered, even after entry', async () => {
  for (const change of [{ status: 'unconfigured' }, { updatesPaused: true }, { selected: null }]) {
    const d = fixture();
    await d.tick(300000);
    assert.equal(d.visible, true);
    d.sync(change);
    assert.equal(d.visible, false);
  }
});

test('manual dashboard opened during a socket outage loads slides on the first confirmed snapshot', async () => {
  const d = fixture(['a']);
  d.sync({}, true, false);
  await d.frame.enterGlance();
  assert.equal(d.requests.length, 0);
  await d.sync();
  assert.equal(d.id, 'a');
});

test('a successful single-photo renewal extends access, but a reply after expiry cannot bridge a missed tick', async () => {
  const d = fixture(['only'], 'jellyfin', 3600);
  await d.frame.enterGlance();
  await d.tick(240000);
  await d.tick(60000);
  assert.equal(d.id, 'only');
  const pending = Promise.withResolvers();
  d.respond = () => pending.promise;
  const checking = d.tick(180000);
  d.time += 61000;
  pending.resolve(ok());
  await checking;
  await d.tick(0);
  assert.equal(d.id, undefined);
});

test('a different Jellyfin library loads immediately after denial without old frames or errors', async () => {
  const d = fixture(['a', 'b'], 'jellyfin');
  await d.frame.enterGlance();
  d.respond = () => error(403);
  await d.tick(180000);
  assert.equal(d.id, undefined);
  assert.match(d.frame.issue(), /403/);
  d.respond = null;
  d.ids = ['replacement'];
  await d.change({ generation: 'new', libraryId: 'other' });
  assert.equal(d.id, 'replacement');
  assert.equal(d.frame.issue(), '');
});

test('the hard deadline also clears a private frame without another rotation tick', async t => {
  const d = fixture(['a'], 'jellyfin', 3600);
  await d.frame.enterGlance();
  t.mock.timers.tick(299999);
  assert.equal(d.id, 'a');
  t.mock.timers.tick(1);
  assert.equal(d.id, undefined);
  assert.equal(d.visible, true);
});

test('photo revocation clears as soon as the status arrives even if the error body stalls', async () => {
  const d = fixture(['a', 'b'], 'jellyfin');
  await d.frame.enterGlance();
  const body = Promise.withResolvers();
  d.respond = () => ({ ok: false, status: 401, json: () => body.promise });
  const pending = d.tick(180000);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(d.id, undefined);
  assert.deepEqual(d.closed, ['a', 'b']);
  body.resolve({ error: 'Credentials rejected' });
  await pending;
});

test('a socket interruption during preload does not blacklist a valid file on reconnect', async () => {
  const d = fixture(['a', 'b']);
  const decoding = Promise.withResolvers();
  const release = Promise.withResolvers();
  d.decoding = id => { if (id === 'b') { decoding.resolve(); return release.promise; } };
  const entering = d.frame.enterGlance();
  await decoding.promise;
  d.sync({}, true, false);
  release.resolve();
  await entering;
  d.sync();
  await d.tick(180000);
  assert.equal(d.id, 'b');
});

for (const operation of ['image', 'renewal']) {
  test(`wall clock rollback during a pending ${operation} cannot extend the five-minute access timer`, async t => {
    const d = fixture(['a'], 'jellyfin', 3600);
    if (operation === 'renewal') {
      await d.frame.enterGlance();
      t.mock.timers.tick(240000);
    }
    const started = Promise.withResolvers();
    const reply = Promise.withResolvers();
    d.respond = url => {
      if (!url.includes('/a?')) return;
      started.resolve();
      return reply.promise;
    };
    const pending = operation === 'renewal' ? d.tick(240000) : d.frame.enterGlance();
    await started.promise;
    d.wallOffset -= 3600000;
    d.time += 10000;
    t.mock.timers.tick(10000);
    reply.resolve(operation === 'renewal' ? ok() : new Response('a'));
    await pending;
    t.mock.timers.tick(289999);
    assert.equal(d.id, 'a');
    t.mock.timers.tick(1);
    assert.equal(d.id, undefined);
    assert.equal(d.visible, true);
  });
}

test('wall time still expires a Jellyfin slide if the monotonic clock pauses during sleep', async () => {
  const d = fixture(['a'], 'jellyfin', 3600);
  await d.frame.enterGlance();
  d.wallOffset += 300000;
  await d.tick(0);
  assert.equal(d.id, undefined);
});

test('repeated missing Jellyfin items and revocation snapshots retry only once per interval', async () => {
  const d = fixture(['missing'], 'jellyfin');
  d.respond = url => url.includes('/missing?') && error(404);
  await d.frame.enterGlance();
  for (const generation of ['revoked-1', 'revoked-2']) {
    const count = d.requests.length;
    await d.change({ generation });
    assert.equal(d.visible, true);
    assert.equal(d.id, undefined);
    d.sync({}, true, false);
    await d.sync();
    await d.tick(179999);
    assert.equal(d.requests.length, count);
    await d.tick(1);
    assert.equal(d.requests.length, count + 2);
    assert.equal(d.requests.at(-1).url, `/api/photos/missing?generation=${generation}`);
  }
});

test('revocation before a preload 404 clears the current image and defers the next listing', async () => {
  const d = fixture(['a', 'b'], 'jellyfin');
  const started = Promise.withResolvers();
  const denied = Promise.withResolvers();
  d.respond = url => {
    if (!url.includes('/b?')) return;
    started.resolve();
    return denied.promise;
  };
  const entering = d.frame.enterGlance();
  await started.promise;
  assert.equal(d.id, 'a');
  const signal = d.requests.at(-1).signal;
  d.ids = ['survivor'];
  await d.change({ generation: 'revoked' });
  assert.ok(signal.aborted);
  denied.resolve(error(404));
  await entering;
  assert.equal(d.id, undefined);
  assert.deepEqual(d.closed, ['a']);
  await d.tick(179999);
  assert.equal(d.requests.length, 3);
  await d.tick(1);
  assert.equal(d.id, 'survivor');
});

test('persistent library 401 does not refetch on cover-only generations or discard the draft', async () => {
  const find = settingsFields();
  const requests = [];
  const settings = dashboardSettings({ find, option: (name, id) => ({ name, id }), issue: () => '',
    fetch: async url => { requests.push(url); return error(401); } });
  const { snapshot } = fixture([], 'jellyfin');
  await settings.sync(snapshot);
  find('#second-hand').checked = true;
  for (const generation of ['denied-1', 'denied-2']) {
    await settings.sync({ ...snapshot, artMode: { ...snapshot.artMode, generation } });
  }
  assert.deepEqual(requests, ['/api/photos/libraries?generation=photo%20%2B']);
  assert.match(find('#photo-status').textContent, /401/);
  assert.equal(find('#second-hand').checked, true);
  await settings.sync({ ...snapshot, atAGlance: { ...snapshot.atAGlance, generation: 'new', libraryId: '' } });
  assert.equal(requests.at(-1), '/api/photos/libraries?generation=new');
});

test('cover-only changes refresh active cover settings but not a draft Jellyfin source', async () => {
  const find = settingsFields();
  const requests = [];
  const settings = dashboardSettings({ find, option: (name, id) => ({ name, id }), issue: () => '',
    fetch: async url => { requests.push(url); return url.includes('libraries') ? error(401) : Response.json([]); } });
  const { snapshot } = fixture([], 'covers');
  const sync = generation => settings.sync({ ...snapshot, artMode: { ...snapshot.artMode, available: true, generation } });
  await sync('first');
  await sync('second');
  find('#slide-source').value = 'jellyfin';
  await find('#slide-source').onchange();
  await sync('third');
  assert.equal(find('#slide-source').value, 'jellyfin');
  assert.deepEqual(requests, ['/api/art-mode/covers?generation=first', '/api/art-mode/covers?generation=second',
    '/api/photos/libraries?generation=photo%20%2B']);
  find('#slide-source').value = 'covers';
  await find('#slide-source').onchange();
  assert.equal(requests.at(-1), '/api/art-mode/covers?generation=third');
});
