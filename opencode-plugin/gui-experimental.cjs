// OpenCode supplies these modules in both GUI processes. No npm installation is needed.
const { Plugin, Ipc } = require('@opencode/plugin/gui');
const { Schema } = require('effect');
const { createEffect } = require('solid-js');

function contract(id) {
  return Ipc.define({
    id,
    state: Schema.Union([Schema.Null, Schema.Struct({ nonce: Schema.String, id: Schema.String, cwd: Schema.String })]),
    methods: { finish: { input: Schema.Struct({ nonce: Schema.String, error: Schema.String }) } },
  });
}

module.exports = Plugin.define({
  os: ['macos', 'linux'],
  setup(ctx) {
    if (ctx.app.platform !== 'desktop') return;
    const main = ctx.main(contract(ctx.id));
    let active;
    const finish = (operation, error) => {
      if (active !== operation || operation.done || ctx.signal.aborted) return;
      operation.done = true;
      void main.finish({ nonce: operation.nonce, error }).catch(() => {});
    };
    const confirm = operation => {
      const current = ctx.sessions.current();
      if (operation.opened && current?.id === operation.id && current.server.builtin &&
          current.server.id === 'sidecar' && current.location?.directory === operation.cwd) {
        finish(operation, '');
      }
    };
    createEffect(() => {
      const request = main.state();
      if (!request) { active = undefined; return; }
      if (active?.nonce !== request.nonce) active = { ...request, started: false, opened: false, done: false };
      const operation = active;
      const server = ctx.servers.get('sidecar');
      if (!operation.started && ctx.layout.ready() && server?.builtin && server.connected) {
        operation.started = true;
        void server.client.session.get({ sessionID: operation.id }, { signal: ctx.signal }).then(session => {
          if (active !== operation || ctx.signal.aborted) return;
          if (session?.id !== operation.id || session.location?.directory !== operation.cwd) {
            finish(operation, 'The desktop server does not have this session in its recorded workspace. Connect OpenCode to the same history database.');
            return;
          }
          operation.opened = true;
          ctx.tabs.open({ server: 'sidecar', id: operation.id }, { focus: true });
          confirm(operation);
        }).catch(() => finish(operation, 'The desktop server could not read this session. Check that OpenCode uses the same history database.'));
      }
      confirm(operation);
    });
    ctx.signal.addEventListener('abort', () => { active = undefined; }, { once: true });
  },
  async main(ctx) {
    const fs = require('node:fs');
    const path = require('node:path');
    const os = require('node:os');
    const net = require('node:net');
    const { randomUUID } = require('node:crypto');
    const directory = path.join(process.env.XDG_CACHE_HOME || path.join(os.homedir(), '.cache'), 'session-finder/opencode');
    fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
    const permissions = fs.lstatSync(directory);
    if (!permissions.isDirectory() || permissions.isSymbolicLink() || permissions.uid !== process.getuid() || (permissions.mode & 0o077)) {
      throw new Error('Session Finder requires a private, owned OpenCode socket directory');
    }
    const socket = path.join(directory, `desktop-${process.pid}-${randomUUID().slice(0, 6)}.sock`);
    if (Buffer.byteLength(socket) > 103) throw new Error('Session Finder OpenCode socket path is too long');
    let pending;
    const clients = new Set();
    const reply = (stream, value) => { if (!stream.destroyed) stream.end(JSON.stringify(value) + '\n'); };
    const complete = error => {
      const operation = pending;
      if (!operation) return;
      pending = undefined;
      clearTimeout(operation.timer);
      reply(operation.stream, error ? { ok: false, error } : { ok: true, id: operation.id, cwd: operation.cwd });
      provider.changed(operation.window);
    };
    const provider = ctx.provide(contract(ctx.id), {
      state: window => pending?.window === window ? { nonce: pending.nonce, id: pending.id, cwd: pending.cwd } : null,
      async finish(input, caller) {
        if (!pending || caller.window !== pending.window || input.nonce !== pending.nonce) throw new Error('Expired or wrong-window open acknowledgement');
        if (!input.error) {
          const win = ctx.windows.get(caller.window);
          if (!win || win.isDestroyed()) { complete('The OpenCode window closed'); return; }
          if (win.isMinimized()) win.restore();
          win.show();
          win.focus();
        }
        complete(input.error);
      },
    });
    const stopClose = ctx.windows.on('close', win => { if (pending?.window === win.id) complete('The OpenCode window closed'); });
    const stopOpen = ctx.windows.on('open', win => {
      if (pending && pending.window === undefined && !win.isDestroyed()) {
        pending.window = win.id;
        provider.changed(win.id);
      }
    });
    const server = net.createServer(stream => {
      clients.add(stream);
      let buffer = Buffer.alloc(0);
      let received = false;
      stream.setTimeout(15000, () => stream.destroy());
      stream.on('error', () => {});
      stream.once('close', () => {
        clients.delete(stream);
        if (pending?.stream === stream) complete('The opening request disconnected');
      });
      stream.on('data', chunk => {
        if (received) return;
        if (buffer.length + chunk.length > 16384) { received = true; reply(stream, { ok: false, error: 'Open request is too large' }); return; }
        buffer = Buffer.concat([buffer, chunk]);
        const end = buffer.indexOf(10);
        if (end < 0) return;
        received = true;
        try {
          const request = JSON.parse(buffer.subarray(0, end).toString('utf8'));
          if (!request || request.version !== 1 || typeof request.id !== 'string' || !/^ses_[A-Za-z0-9_-]+$/.test(request.id) ||
              typeof request.cwd !== 'string' || !path.isAbsolute(request.cwd) || /[\x00-\x1f\x7f]/.test(request.cwd)) throw new Error('Invalid OpenCode opening request');
          if (pending) throw new Error('Another OpenCode opening request is still pending');
          const win = ctx.windows.focused() || ctx.windows.list()[0];
          pending = { ...request, nonce: randomUUID(), stream, window: win?.id,
            timer: setTimeout(() => complete('OpenCode did not confirm the session; check the desktop helper is enabled and the server is connected'), 12000) };
          if (win && !win.isDestroyed()) provider.changed(win.id);
          else require('electron').app.emit('activate');
        } catch (error) { reply(stream, { ok: false, error: String(error.message || error) }); }
      });
    });
    server.maxConnections = 8;
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(socket, () => { fs.chmodSync(socket, 0o600); resolve(); });
    });
    server.on('error', () => complete('The desktop helper socket failed'));
    ctx.onCleanup(() => {
      complete('The desktop helper stopped');
      stopClose();
      stopOpen();
      for (const client of clients) client.destroy();
      return new Promise(resolve => server.close(resolve));
    });
  },
});
