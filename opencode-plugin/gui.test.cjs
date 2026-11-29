const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const vm = require('node:vm');
const net = require('node:net');

function load(electron) {
  const file = path.join(__dirname, 'gui-experimental.cjs');
  assert.ok(fs.existsSync(file), 'native desktop helper must exist');
  const effects = [];
  const schema = new Proxy({}, { get: () => () => ({}) });
  const module = { exports: {} };
  vm.runInNewContext(fs.readFileSync(file, 'utf8'), {
    module, exports: module.exports, console, setTimeout, clearTimeout, Buffer, process,
    require(name) {
      if (name === '@opencode/plugin/gui') return { Plugin: { define: x => x }, Ipc: { define: spec => ({ spec, id: spec.id }) } };
      if (name === 'effect') return { Schema: schema };
      if (name === 'solid-js') return { createEffect: fn => { effects.push(fn); fn(); } };
      if (name === 'electron' && electron) return electron;
      return require(name);
    },
  });
  return { plugin: module.exports.default ?? module.exports, pump: () => effects.forEach(fn => fn()) };
}

test('native desktop helper confirms the mounted session, not merely a tab request', async () => {
  const { plugin, pump } = load();
  let mounted;
  let request = { nonce: 'one', id: 'ses_example', cwd: '/work O\'Brien' };
  const replies = [];
  let opened;
  const server = { id: 'sidecar', builtin: true, connected: true, client: {
    session: { get: async input => {
      assert.equal(input.sessionID, 'ses_example');
      return { id: 'ses_example', location: { directory: '/work O\'Brien' } };
    } },
  } };
  const abort = new AbortController();
  plugin.setup({
    id: 'session-finder-opencode', signal: abort.signal,
    app: { platform: 'desktop' }, layout: { ready: () => true },
    servers: { get: id => { assert.equal(id, 'sidecar'); return server; } },
    main: () => ({ state: () => request, finish: async value => { replies.push(value); } }),
    sessions: { current: () => mounted },
    tabs: { open: (target, options) => { opened = { target, options }; } },
  });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(opened.target.id, 'ses_example');
  assert.equal(opened.target.server, 'sidecar');
  assert.equal(opened.options.focus, true);
  assert.equal(replies.length, 0);
  mounted = { id: 'ses_example', server, location: { directory: '/wrong' } };
  pump();
  assert.equal(replies.length, 0);
  mounted.location.directory = '/work O\'Brien';
  pump();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(replies.length, 1);
  assert.equal(replies[0].nonce, 'one');
  assert.equal(replies[0].error, '');
  pump();
  assert.equal(replies.length, 1);
  request = null;
  abort.abort();
});

test('helper refuses missing sessions and another workspace before opening a tab', async () => {
  for (const result of [undefined, { id: 'ses_other', location: { directory: '/work' } }, { id: 'ses_example', location: { directory: '/other' } }]) {
    const { plugin } = load();
    const replies = [];
    plugin.setup({
      id: 'session-finder-opencode', signal: new AbortController().signal,
      app: { platform: 'desktop' }, layout: { ready: () => true },
      main: () => ({ state: () => ({ nonce: 'one', id: 'ses_example', cwd: '/work' }), finish: async value => replies.push(value) }),
      servers: { get: () => ({ id: 'sidecar', builtin: true, connected: true, client: { session: { get: async () => result } } }) },
      sessions: { current: () => undefined },
      tabs: { open: () => assert.fail('must not open a mismatched session') },
    });
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(replies.length, 1);
    assert.ok(replies[0].error);
  }
});

test('main uses a private socket, delivers one request, and waits for its window acknowledgement', async t => {
  const root = fs.mkdtempSync('/tmp/sf-oc-');
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const oldCache = process.env.XDG_CACHE_HOME;
  process.env.XDG_CACHE_HOME = root;
  t.after(() => { if (oldCache === undefined) delete process.env.XDG_CACHE_HOME; else process.env.XDG_CACHE_HOME = oldCache; });
  const { plugin } = load();
  let impl;
  let changed;
  let focused = false;
  const cleanups = [];
  const win = { id: 7, isDestroyed: () => false, isMinimized: () => false, show() {}, focus() { focused = true; } };
  await plugin.main({
    id: 'session-finder-opencode', signal: new AbortController().signal,
    windows: { focused: () => win, list: () => [win], get: id => id === 7 ? win : undefined, on: () => () => {} },
    onCleanup: fn => cleanups.push(fn),
    provide: (token, value) => { impl = value; return { changed: id => { assert.equal(id, 7); changed?.(); } }; },
  });
  t.after(async () => { for (const fn of cleanups.reverse()) await fn(); });
  const directory = path.join(root, 'session-finder/opencode');
  const socket = path.join(directory, fs.readdirSync(directory).find(name => name.endsWith('.sock')));
  assert.equal(fs.statSync(path.dirname(socket)).mode & 0o777, 0o700);
  assert.equal(fs.statSync(socket).mode & 0o777, 0o600);
  async function rejected(payload) {
    const client = net.connect(socket);
    t.after(() => client.destroy());
    let data = '';
    client.on('data', chunk => { data += chunk; });
    client.write(payload);
    await new Promise(resolve => client.once('end', resolve));
    const result = JSON.parse(data);
    assert.equal(result.ok, false);
    return result;
  }
  for (const payload of [
    '{bad json}\n',
    JSON.stringify({version:2,id:'ses_example',cwd:'/work'}) + '\n',
    JSON.stringify({version:1,id:'ses_../bad',cwd:'/work'}) + '\n',
    JSON.stringify({version:1,id:'ses_example',cwd:'relative'}) + '\n',
    'x'.repeat(16385),
  ]) {
    assert.ok((await rejected(payload)).error);
    assert.equal(impl.state(7), null);
  }
  const stream = net.connect(socket);
  t.after(() => stream.destroy());
  let reply = '';
  stream.on('data', data => { reply += data; });
  await new Promise(resolve => stream.once('connect', resolve));
  const delivered = new Promise(resolve => { changed = resolve; });
  stream.write(JSON.stringify({ version: 1, id: 'ses_example', cwd: '/work' }) + '\n');
  await delivered;
  const request = impl.state(7);
  assert.equal(request.id, 'ses_example');
  assert.equal(impl.state(8), null);
  assert.equal(reply, '');
  assert.match((await rejected(JSON.stringify({version:1,id:'ses_other',cwd:'/other'}) + '\n')).error, /pending/);
  assert.equal(impl.state(7).nonce, request.nonce);
  await assert.rejects(() => impl.finish({ nonce: request.nonce, error: '' }, { window: 8 }));
  impl.finish({ nonce: request.nonce, error: '' }, { window: 7 });
  await new Promise(resolve => stream.once('end', resolve));
  assert.deepEqual(JSON.parse(reply), { ok: true, id: 'ses_example', cwd: '/work' });
  assert.equal(focused, true);
  assert.equal(impl.state(7), null);
});

test('a desktop with no windows activates and delivers the request to its new window', async t => {
  const root = fs.mkdtempSync('/tmp/sf-oc-');
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const oldCache = process.env.XDG_CACHE_HOME;
  process.env.XDG_CACHE_HOME = root;
  t.after(() => { if (oldCache === undefined) delete process.env.XDG_CACHE_HOME; else process.env.XDG_CACHE_HOME = oldCache; });
  const listeners = new Map();
  let impl;
  let window;
  const cleanups = [];
  let activated = false;
  const { plugin } = load({ app: { emit(event) {
    assert.equal(event, 'activate');
    activated = true;
    window = { id: 9, isDestroyed: () => false, isMinimized: () => false, show() {}, focus() {} };
    listeners.get('open')(window);
  } } });
  await plugin.main({
    id: 'session-finder-opencode',
    windows: { focused: () => window, list: () => window ? [window] : [], get: () => window,
      on: (event, fn) => { listeners.set(event, fn); return () => listeners.delete(event); } },
    onCleanup: fn => cleanups.push(fn),
    provide: (token, value) => { impl = value; return { changed(id) {
      if (!impl.state(id)) return;
      const request = impl.state(id);
      void impl.finish({ nonce: request.nonce, error: '' }, { window: id });
    } }; },
  });
  t.after(async () => { for (const fn of cleanups.reverse()) await fn(); });
  const directory = path.join(root, 'session-finder/opencode');
  const stream = net.connect(path.join(directory, fs.readdirSync(directory)[0]));
  t.after(() => stream.destroy());
  let reply = '';
  stream.on('data', data => { reply += data; });
  stream.write(JSON.stringify({version:1,id:'ses_example',cwd:'/work'}) + '\n');
  await new Promise(resolve => stream.once('end', resolve));
  assert.equal(activated, true);
  assert.deepEqual(JSON.parse(reply), {ok:true,id:'ses_example',cwd:'/work'});
});

test('main rejects relative XDG_CACHE_HOME', async t => {
  const oldCache = process.env.XDG_CACHE_HOME;
  process.env.XDG_CACHE_HOME = 'relative/cache';
  t.after(() => { if (oldCache === undefined) delete process.env.XDG_CACHE_HOME; else process.env.XDG_CACHE_HOME = oldCache; });
  const { plugin } = load();
  await assert.rejects(
    () => plugin.main({
      id: 'session-finder-opencode',
      windows: { focused: () => undefined, list: () => [], get: () => undefined, on: () => () => {} },
      onCleanup: () => {},
      provide: () => ({ changed: () => {} }),
    }),
    /absolute XDG_CACHE_HOME/,
  );
});

test('disconnecting before a window opens and activation errors clean up pending state without notifying undefined', async t => {
  const root = fs.mkdtempSync('/tmp/sf-oc-');
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const oldCache = process.env.XDG_CACHE_HOME;
  process.env.XDG_CACHE_HOME = root;
  t.after(() => { if (oldCache === undefined) delete process.env.XDG_CACHE_HOME; else process.env.XDG_CACHE_HOME = oldCache; });
  const listeners = new Map();
  let impl;
  let win;
  let shouldThrow = true;
  const changedIds = [];
  const cleanups = [];
  const { plugin } = load({ app: { emit() {
    if (shouldThrow) throw new Error('activation failed');
    // Second call leaves no window open so we can test disconnect before window creation.
  } } });
  await plugin.main({
    id: 'session-finder-opencode',
    windows: {
      focused: () => win,
      list: () => (win ? [win] : []),
      get: id => (win?.id === id ? win : undefined),
      on: (event, fn) => { listeners.set(event, fn); return () => listeners.delete(event); },
    },
    onCleanup: fn => cleanups.push(fn),
    provide: (_token, value) => {
      impl = value;
      return {
        changed(id) {
          changedIds.push(id);
          const req = impl.state(id);
          if (req) void impl.finish({ nonce: req.nonce, error: '' }, { window: id });
        },
      };
    },
  });
  t.after(async () => { for (const fn of cleanups.reverse()) await fn(); });
  const directory = path.join(root, 'session-finder/opencode');
  const socket = path.join(directory, fs.readdirSync(directory).find(name => name.endsWith('.sock')));

  // 1. Activation throwing replies with error and clears pending immediately.
  {
    const client = net.connect(socket);
    t.after(() => client.destroy());
    let data = '';
    client.on('data', chunk => { data += chunk; });
    client.write(`${JSON.stringify({ version: 1, id: 'ses_fail', cwd: '/work' })}\n`);
    await new Promise(resolve => client.once('end', resolve));
    const result = JSON.parse(data);
    assert.equal(result.ok, false);
    assert.match(result.error, /activation failed/);
  }

  // 2. Client disconnects before a window opens -> must not call provider.changed(undefined).
  shouldThrow = false;
  {
    const client = net.connect(socket);
    await new Promise(resolve => client.once('connect', resolve));
    client.write(`${JSON.stringify({ version: 1, id: 'ses_drop', cwd: '/work' })}\n`);
    await new Promise(resolve => setTimeout(resolve, 20));
    client.destroy();
    await new Promise(resolve => setTimeout(resolve, 20));
  }
  assert.deepEqual(changedIds, []);

  // 3. Multi-chunk request succeeds once a window exists (proving pending was cleared cleanly).
  win = { id: 11, isDestroyed: () => false, isMinimized: () => false, show() {}, focus() {} };
  {
    const client = net.connect(socket);
    t.after(() => client.destroy());
    let data = '';
    client.on('data', chunk => { data += chunk; });
    const payload = `${JSON.stringify({ version: 1, id: 'ses_chunked', cwd: '/work' })}\n`;
    client.write(payload.slice(0, 12));
    await new Promise(resolve => setTimeout(resolve, 10));
    client.write(payload.slice(12));
    await new Promise(resolve => client.once('end', resolve));
    assert.deepEqual(JSON.parse(data), { ok: true, id: 'ses_chunked', cwd: '/work' });
  }
  assert.deepEqual(changedIds, [11, 11]);
});
