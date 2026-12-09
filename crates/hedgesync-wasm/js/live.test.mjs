// The WASM session in Node against the Rust test server.
// Run: node --test crates/hedgesync-wasm/js/*.test.mjs (after building pkg/ and
// `cargo build -p hedgesync-testserver`).
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { LiveSession, anonymousCookie, runCall } from './host.mjs';

const root = fileURLToPath(new URL('../../..', import.meta.url));
const wasm = createRequire(import.meta.url)('../pkg/hedgesync_wasm.js');

const servers = [];
after(() => { for (const s of servers) s.stdin.end(); });

async function startServer(notes) {
  const bin = process.env.HEDGESYNC_TESTSERVER ?? `${root}target/debug/hedgesync-testserver`;
  const child = spawn(bin, [JSON.stringify(notes)], { stdio: ['pipe', 'pipe', 'inherit'] });
  servers.push(child);
  const url = await new Promise((resolve) => child.stdout.once('data', d => resolve(String(d).trim())));
  return url;
}

async function open(serverUrl, noteId, extra = {}) {
  const cookie = extra.cookie ?? await anonymousCookie(wasm, serverUrl);
  return LiveSession.open(wasm, { serverUrl, noteId, cookie, WebSocket, ackTimeoutMs: 800, ...extra });
}

const download = (url, id) => fetch(`${url}/${id}/download`).then(r => r.text());

test('edits reach the server and other clients', async () => {
  const url = await startServer({ note: 'hello world' });
  const a = await open(url, 'note');
  const b = await open(url, 'note');
  assert.equal(a.text, 'hello world');
  const remote = b.waitFor(e => e.type === 'remote');
  a.setText('hello brave world');
  await a.flush();
  await remote;
  assert.equal(b.text, 'hello brave world');
  assert.equal(await download(url, 'note'), 'hello brave world');
  a.stop(); b.stop();
});

test('merge keeps concurrent edits', async () => {
  const url = await startServer({ note: 'one\ntwo\nthree\n' });
  const other = await open(url, 'note');
  other.setText('one\ntwo\nthree\nfour\n');
  await other.flush();
  const route = await open(url, 'note');
  const merged = route.merge('one\ntwo\nthree\n', 'one\nTWO\nthree\n');
  assert.deepEqual(merged, { text: 'one\nTWO\nthree\nfour\n', mergedOthers: true, conflicts: [] });
  await route.flush();
  assert.equal(await download(url, 'note'), 'one\nTWO\nthree\nfour\n');
  assert.equal(route.replaceIfUnchanged('one\ntwo\nthree\n', 'x'), false);
  other.stop(); route.stop();
});

test('surrogate pairs survive the round trip', async () => {
  const url = await startServer({ note: 'a😀b' });
  const a = await open(url, 'note');
  const b = await open(url, 'note');
  const remote = b.waitFor(e => e.type === 'remote');
  a.setText('a😀😁b');
  await a.flush();
  await remote;
  assert.equal(b.text, 'a😀😁b');
  a.stop(); b.stop();
});

test('silently dropped edits are reported as forbidden', async () => {
  const url = await startServer({ note: { document: 'x', drop: true } });
  const live = await open(url, 'note', { cookie: 'connect.sid=good', signedIn: true });
  live.setText('y');
  await assert.rejects(live.flush(), (e) => e.kind === 'forbidden');
});

/** Resolve once `cond()` holds, checking now and after every event. */
const until = (session, cond) => cond() ? Promise.resolve() : session.waitFor(() => cond());

test('cursors reach other clients', async () => {
  const url = await startServer({ note: 'one\ntwo' });
  const a = await open(url, 'note');
  const b = await open(url, 'note');
  const others = (s) => s.users.filter(u => !u.self);
  await until(b, () => others(b).length === 1 && b.users.some(u => u.self));
  a.setCursor({ line: 1, ch: 2 });
  await until(b, () => others(b)[0]?.cursor?.line === 1);
  assert.deepEqual(others(b)[0].cursor, { line: 1, ch: 2 });
  a.setCursor(null);
  await until(b, () => others(b)[0]?.cursor === null);
  a.stop();
  await until(b, () => others(b).length === 0);
  b.stop();
});

test('operations: diff, transform, compose, apply (UTF-16 offsets)', () => {
  const a = 'one 😀 two';
  const op = wasm.diff(a, 'one 😀 2');
  assert.deepEqual(JSON.parse(op), [7, '2', -3], 'offsets in UTF-16 units, insert before delete');
  assert.equal(wasm.apply(op, a), 'one 😀 2');
  const [mine, theirs] = JSON.parse(wasm.transform(JSON.stringify([3, 'X']), JSON.stringify(['Y', 3])));
  assert.equal(wasm.apply(JSON.stringify(theirs), wasm.apply(JSON.stringify([3, 'X']), 'abc')), 'YabcX');
  assert.equal(wasm.apply(JSON.stringify(mine), 'Yabc'), 'YabcX');
  assert.deepEqual(JSON.parse(wasm.compose(JSON.stringify(['a', 1]), JSON.stringify([1, 'b', 1]))), ['ab', 1]);
  assert.throws(() => wasm.apply(JSON.stringify([5]), 'abc'));
});

test('HTTP calls run through the host transport', async () => {
  const url = await startServer({ note: '# Title\nbody' });
  assert.equal(await runCall(wasm, { call: 'download', serverUrl: url, noteId: 'note' }), '# Title\nbody');
  const created = await runCall(wasm, { call: 'create', serverUrl: url, text: 'new' });
  assert.equal(await download(url, created.noteId), 'new');
  await assert.rejects(runCall(wasm, { call: 'info', serverUrl: url, noteId: 'missing' }), { kind: 'not_found' });
  await assert.rejects(runCall(wasm, { call: 'profile', serverUrl: url }), { kind: 'unauthorized' });
  const conventions = await runCall(wasm, { call: 'conventions', serverUrl: url });
  assert.equal(conventions.headerStyle, 'keep-case');
  assert.equal(conventions.uploads, 'registered');
  assert.ok(conventions.uploadTypes.includes('image/png'));
});
