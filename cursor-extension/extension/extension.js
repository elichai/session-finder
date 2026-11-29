// Cursor URI handler for Session Finder (`cursor://session-finder.cursor-session-opener/open?id=...&cwd=...`).
// Switching folders via `vscode.openFolder` reloads the extension host, so pending opens are
// stored briefly in `globalState` and resumed once the target workspace activates.
const vscode = require('vscode');
const path = require('node:path');

const URI_AUTHORITY = 'session-finder.cursor-session-opener';
const PENDING_KEY = 'pendingSession';
const PENDING_TTL_MS = 120_000;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const CONTROL_CHAR_RE = /[\x00-\x1f\x7f]/;

exports.activate = async context => {
  const output = vscode.window.createOutputChannel('Session Finder', { log: true });
  output.info('Cursor session opener ready');

  const parseSession = (id, cwd) => {
    if (
      typeof id !== 'string'
      || !UUID_RE.test(id)
      || typeof cwd !== 'string'
      || !path.isAbsolute(cwd)
      || CONTROL_CHAR_RE.test(cwd)
    ) {
      throw new Error('Invalid Cursor session link.');
    }
    return { id: id.toLowerCase(), cwd: path.resolve(cwd) };
  };

  const matchesWorkspace = target => vscode.workspace.workspaceFolders?.some(folder => (
    folder.uri.scheme === 'file' && path.resolve(folder.uri.fsPath) === target.cwd
  ));

  const report = error => {
    const message = `Session Finder: ${error?.message || String(error)}`;
    output.error(message);
    vscode.window.showErrorMessage(message);
  };

  const openSession = async target => {
    await context.globalState.update(PENDING_KEY, undefined);
    output.info(`Opening Cursor session ${target.id} in ${target.cwd}`);
    const commands = await vscode.commands.getCommands(true);
    if (commands.includes('glass.openAgentById')) {
      if (await vscode.commands.executeCommand('glass.openAgentById', target.id) !== true) {
        throw new Error(`Cursor could not open session ${target.id}. The chat may no longer exist.`);
      }
      output.info(`Opened Cursor session ${target.id}`);
    } else {
      await vscode.commands.executeCommand('_workbench.open', `cursor.agent://local/${target.id}`);
      output.info(`Requested Cursor session ${target.id} in classic mode; Cursor may show its transcript if the chat is unavailable.`);
    }
  };

  context.subscriptions.push(output, vscode.window.registerUriHandler({
    async handleUri(uri) {
      try {
        const params = new URLSearchParams(uri.query);
        const ids = params.getAll('id');
        const directories = params.getAll('cwd');
        if (
          uri.scheme !== 'cursor'
          || uri.authority !== URI_AUTHORITY
          || uri.path !== '/open'
          || uri.fragment
          || ids.length !== 1
          || directories.length !== 1
          || [...params.keys()].some(key => key !== 'id' && key !== 'cwd')
        ) {
          throw new Error('Invalid Cursor session link.');
        }
        const target = parseSession(ids[0], directories[0]);
        if (matchesWorkspace(target)) {
          await openSession(target);
        } else {
          await context.globalState.update(PENDING_KEY, { ...target, requestedAt: Date.now() });
          output.info(`Switching to session directory ${target.cwd}`);
          try {
            await vscode.commands.executeCommand(
              'vscode.openFolder',
              vscode.Uri.file(target.cwd),
              { forceReuseWindow: true },
            );
          } catch (error) {
            await context.globalState.update(PENDING_KEY, undefined);
            throw error;
          }
        }
      } catch (error) {
        report(error);
      }
    },
  }));

  try {
    const pending = context.globalState.get(PENDING_KEY);
    if (pending) {
      const age = Date.now() - pending.requestedAt;
      if (!Number.isFinite(age) || age < 0 || age > PENDING_TTL_MS) {
        await context.globalState.update(PENDING_KEY, undefined);
        return;
      }
      const target = parseSession(pending.id, pending.cwd);
      if (matchesWorkspace(target)) await openSession(target);
    }
  } catch (error) {
    await context.globalState.update(PENDING_KEY, undefined);
    report(error);
  }
};
