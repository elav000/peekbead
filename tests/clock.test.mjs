import test from 'node:test';
import assert from 'node:assert/strict';
import { startClock } from '../web/ui.js';

test('clock ticks on whole seconds even when snapshots arrive between ticks', t => {
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 1900 });
  const ticks = [];
  function render() {
    const second = Math.floor(Date.now() / 1000);
    if (second !== ticks.at(-1)?.second) ticks.push({ second, time: Date.now() });
  }
  startClock(render);
  t.mock.timers.tick(100);
  t.mock.timers.tick(1000);
  t.mock.timers.tick(50);
  render(); // WebSocket snapshot shortly after the boundary
  t.mock.timers.tick(950);
  assert.deepEqual(ticks.map(tick => tick.time), [1900, 2000, 3000, 4000]);
});

test('late callbacks realign without replaying missed seconds', t => {
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 1000 });
  const ticks = [];
  startClock(() => ticks.push(Date.now()));
  t.mock.timers.tick(3400);
  t.mock.timers.tick(600);
  assert.deepEqual(ticks, [1000, 4400, 5000]);
});
