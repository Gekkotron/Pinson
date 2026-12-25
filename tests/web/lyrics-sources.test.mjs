// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import * as api from '../../web/js/api.js';
import { listSaver, moveSource, oneAtATime, sourcesUpdate, switchSource, timedLoad, timingLabel } from '../../web/js/lyrics-sources.js';

const source = (id, extra = {}) => ({ id, name: id, enabled: true, needsLogin: false, configured: true, timing: 'line', ...extra });
const list = (...sources) => ({ preferWordByWord: false, sources });
const ids = (l) => l.sources.map((s) => s.id).join('');

test('a source moves up and down, and stops at the ends', () => {
  const l = list(source('a'), source('b'), source('c'));
  assert.equal(ids(moveSource(l, 'c', -1)), 'acb');
  assert.equal(ids(moveSource(l, 'a', 1)), 'bac');
  assert.equal(ids(moveSource(l, 'a', -1)), 'abc');
  assert.equal(ids(moveSource(l, 'c', 1)), 'abc');
  assert.equal(ids(moveSource(l, 'gone', 1)), 'abc');
  assert.equal(ids(l), 'abc', 'the list given is left alone');
});

test('a source switches on and off, but not on before its login is set up', () => {
  const l = list(source('a'), source('b', { enabled: false, needsLogin: true, configured: false }));
  assert.equal(switchSource(l, 'a', false).sources[0].enabled, false);
  assert.equal(l.sources[0].enabled, true);
  assert.equal(switchSource(l, 'b', true).sources[1].enabled, false);
});

test('the update lists every source in order and the ones that are on', () => {
  const l = { ...list(source('b'), source('a', { enabled: false })), preferWordByWord: true };
  assert.deepEqual(sourcesUpdate(l), { preferWordByWord: true, order: ['b', 'a'], enabled: ['b'] });
});

test('timing levels have words, an unknown one none', () => {
  assert.equal(timingLabel('word'), 'Up to word-by-word');
  assert.equal(timingLabel('new'), '');
});

/** A `put` answered by hand: `calls` are the lists sent, `answer(err?)` settles the oldest one. */
function manualPut() {
  const calls = [];
  const open = [];
  const put = (l) => {
    calls.push(l);
    return new Promise((ok, no) => open.push((err) => (err ? no(err) : ok())));
  };
  const answer = async (err) => {
    open.shift()(err);
    await new Promise((r) => setTimeout(r));
  };
  return { put, calls, answer };
}

test('quick changes are saved one at a time, skipping the ones in between', async () => {
  const { put, calls, answer } = manualPut();
  const events = [];
  const save = listSaver(put, { onSaved: () => events.push('saved'), onError: (e) => events.push(e.message) });
  save(1);
  save(2);
  save(3);
  assert.deepEqual(calls, [1]);
  await answer(new Error('lost'));
  assert.deepEqual(calls, [1, 3]);
  assert.deepEqual(events, []);
  await answer();
  assert.deepEqual(events, ['saved']);
  save(4);
  await answer(new Error('down'));
  assert.deepEqual(events, ['saved', 'down']);
});

test('a second open while the sheet is loading or open is ignored', async () => {
  let opens = 0;
  let close;
  const open = oneAtATime(async () => {
    opens += 1;
    await new Promise((r) => (close = r));
  });
  const first = open();
  await open();
  await open();
  assert.equal(opens, 1, 'a double tap opens one sheet');
  close();
  await first;
  const second = open();
  assert.equal(opens, 2, 'once closed it opens again');
  close();
  await second;
});

test('a failed open lets the next one through', async () => {
  let opens = 0;
  const open = oneAtATime(async () => {
    opens += 1;
    throw new Error('offline');
  });
  await assert.rejects(open(), /offline/);
  await assert.rejects(open(), /offline/);
  assert.equal(opens, 2);
});

test('a stalled load gives up after its timeout, and the next tap asks again', async (t) => {
  // A fetch that never answers, like a server gone without a quick connection error; it only
  // ends when its signal aborts, as the browser's does.
  const requests = [];
  t.mock.method(globalThis, 'fetch', (path, opts) => {
    requests.push(path);
    return new Promise((_, no) => {
      if (opts.signal) opts.signal.addEventListener('abort', () => no(opts.signal.reason));
    });
  });
  const open = oneAtATime(() => timedLoad(api.lyricsSources, 20));
  await assert.rejects(open(), /Server unreachable/);
  await assert.rejects(open(), /Server unreachable/);
  assert.deepEqual(requests, ['/api/lyrics/sources', '/api/lyrics/sources'], 'each tap after the timeout starts a request');
});

test('a body that stalls after the headers gives up too, instead of answering null', async (t) => {
  // The headers came, then the body stopped: send() turns the aborted json() into null, so the
  // load itself resolves; the timeout must still count as a failure.
  t.mock.method(globalThis, 'fetch', (_path, opts) =>
    Promise.resolve({
      ok: true,
      status: 200,
      json: () => new Promise((_, no) => opts.signal.addEventListener('abort', () => no(opts.signal.reason))),
    }),
  );
  await assert.rejects(timedLoad(api.lyricsSources, 20), /Server unreachable/);
});

test('an answer that is not a list object is a failure, so the sheet keeps what it had', async (t) => {
  t.mock.method(globalThis, 'fetch', () => Promise.resolve({ ok: true, status: 204, json: () => Promise.resolve(null) }));
  await assert.rejects(timedLoad(api.lyricsSources, 1000), /Unexpected answer/);
  const kept = list(source('a'));
  assert.equal(await timedLoad(api.lyricsSources, 1000).catch(() => kept), kept);
});

test('the timeout works without AbortSignal.timeout, and stops once the load settled', async (t) => {
  // Older browsers (before Chrome 103 / Safari 16) have no AbortSignal.timeout.
  t.mock.method(AbortSignal, 'timeout', () => {
    throw new TypeError('AbortSignal.timeout is not a function');
  });
  let signal;
  const answer = list(source('a'));
  assert.equal(
    await timedLoad((s) => {
      signal = s;
      return Promise.resolve(answer);
    }, 20),
    answer,
  );
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(signal.aborted, false, 'a settled load is not aborted later');

  t.mock.method(globalThis, 'fetch', (_path, opts) => new Promise((_, no) => opts.signal.addEventListener('abort', () => no(opts.signal.reason))));
  await assert.rejects(timedLoad(api.lyricsSources, 20), /Server unreachable/);
});
