#!/usr/bin/env node

// Linux fixture dependencies: Xvfb, xwininfo, a C compiler, Xlib headers, and Node's ws module.
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { agentBrowserFailureReason } from './lib/rdp-route-opener-reasons.js';

const { WebSocketServer } = createRequire(import.meta.url)('ws');
const execute = promisify(execFile);
const binary = realpathSync(process.argv[2]);
const root = mkdtempSync('/tmp/ab1956-');
const home = join(root, 'home');
const agentHome = join(home, '.agent-browser');
const socketDir = join(root, 'socket');
const pidFile = join(socketDir, 'runtime-host.pid');
const profiles = join(agentHome, 'runtime-profiles');
const profile = 'route-smoke';
const managedParent = join(profiles, profile);
const executable = join(root, 'display-stub');
const externalParent = join(root, 'absent-external');
const external = join(externalParent, 'user-data');
const reason = 'private_epoch_hold:profile_binding_path:parent_missing';
const windowTitle = 'Route viewer profile smoke';
const env = {
  PATH: process.env.PATH,
  HOME: home,
  TMPDIR: '/tmp',
  XDG_RUNTIME_DIR: '/run/user/1000',
  AGENT_BROWSER_HOME: agentHome,
  AGENT_BROWSER_SOCKET_DIR: socketDir,
  AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE: join(root, 'ingress.json'),
  AGENT_BROWSER_RUNTIME_HOST: '1',
  AGENT_BROWSER_IDLE_TIMEOUT_MS: '1500',
  AGENT_BROWSER_SERVICE_RECONCILE_INTERVAL_MS: '0',
};
let display;
const server = createServer((_request, response) => response.end('<title>Fixture route</title>'));
const cdp = new WebSocketServer({ server, path: '/devtools/browser/fixture' });
const target = { targetId: 'fixture-tab', type: 'page', url: 'about:blank', title: '', attached: false };
let routeUrl;
let navigated = false;

cdp.on('connection', (socket) => {
  socket.on('message', (data) => {
    const { id, method, params, sessionId } = JSON.parse(data);
    let result = {};
    switch (method) {
      case 'Target.getTargets':
        result = { targetInfos: [target] };
        break;
      case 'Target.getTargetInfo':
        result = { targetInfo: target };
        break;
      case 'Target.attachToTarget':
        result = { sessionId: 'fixture-session' };
        break;
      case 'Page.navigate':
        if (params.url !== routeUrl) {
          socket.send(JSON.stringify({ id, sessionId, error: {
            code: -32602, message: 'expected the fixture route URL',
          } }));
          return;
        }
        target.url = routeUrl;
        target.title = windowTitle;
        navigated = true;
        result = { frameId: 'fixture-frame' };
        break;
    }
    socket.send(JSON.stringify({ id, sessionId, result }));
  });
});

function command(args, timeout = 40_000) {
  return new Promise((resolve) => {
    execFile(binary, args, { cwd: root, env, timeout }, (error, stdout, stderr) => {
      resolve({ status: error ? error.code ?? error.signal : 0, stdout, stderr });
    });
  });
}

function openArgs(session, selector) {
  // Keep this order in sync with open-rdp-guac-route-displays.js.
  return ['--json', '--session', session, ...selector, '--executable-path', executable,
    '--args', '--no-sandbox', 'open', routeUrl, '--headers',
    JSON.stringify({ 'Remote-User': 'fixture-viewer' })];
}

try {
  mkdirSync(profiles, { recursive: true, mode: 0o700 });
  mkdirSync(socketDir, { mode: 0o700 });
  display = spawn('Xvfb', ['-displayfd', '3', '-nolisten', 'tcp', '-noreset', '-screen', '0', '640x480x24'], {
    env,
    stdio: ['ignore', 'ignore', 'inherit', 'pipe'],
  });
  const [displayName] = await once(display.stdio[3], 'data', { signal: AbortSignal.timeout(5000) });
  assert.match(displayName.toString(), /^\d+\n$/);
  env.DISPLAY = `:${displayName.toString().trim()}`;

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const port = server.address().port;
  routeUrl = `http://127.0.0.1:${port}/route`;
  // Use a native executable so the launcher can verify the profile owner.
  // The same process owns the test window and advertises the fixture endpoint.
  const stubSource = join(root, 'display-stub.c');
  writeFileSync(stubSource, String.raw`
#include <X11/Xlib.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    const char prefix[] = "--user-data-dir=";
    const char *profile = NULL;
    for (int index = 1; index < argc; index++) {
        if (strncmp(argv[index], prefix, sizeof(prefix) - 1) == 0) {
            profile = argv[index] + sizeof(prefix) - 1;
        }
    }
    if (!profile || chdir(profile) != 0) return 1;

    Display *display = XOpenDisplay(NULL);
    if (!display) return 2;
    int screen = DefaultScreen(display);
    Window window = XCreateSimpleWindow(display, RootWindow(display, screen),
        0, 0, 480, 300, 0, BlackPixel(display, screen), WhitePixel(display, screen));
    XStoreName(display, window, "${windowTitle}");
    XMapWindow(display, window);
    XSync(display, False);

    FILE *marker = fopen("DevToolsActivePort", "w");
    if (!marker) return 3;
    fprintf(marker, "%d\n/devtools/browser/fixture\n", ${port});
    if (fclose(marker) != 0) return 4;
    for (;;) pause();
}
`);
  await execute('cc', ['-Wall', '-Wextra', '-Werror', stubSource, '-o', executable, '-lX11'],
    { env, timeout: 5000 });

  assert.equal(existsSync(managedParent), false);
  let finished = false;
  const opened = command(openArgs(profile, ['--runtime-profile', profile]))
    .finally(() => { finished = true; });
  let hostVerified = false;
  while (!finished && !hostVerified) {
    if (existsSync(pidFile)) {
      const pid = Number(readFileSync(pidFile, 'utf8').trim());
      hostVerified = Number.isSafeInteger(pid) && pid > 1
        && realpathSync(`/proc/${pid}/exe`) === binary;
    }
    if (!hostVerified) await delay(20);
  }

  const managed = await opened;
  const payload = JSON.parse(managed.stdout || '{}');
  const observation = JSON.stringify({
    status: managed.status,
    reason: payload.error ?? managed.stderr.trim(),
    openerReason: agentBrowserFailureReason(managed, true),
    hostVerified,
    managedParent: existsSync(managedParent),
  });
  assert.equal(hostVerified, true, observation);
  assert.equal(managed.status, 0, observation);
  assert.equal(payload.success, true);
  assert.equal(payload.data.url, routeUrl);
  assert.equal(navigated, true);
  assert.equal(statSync(managedParent).mode & 0o777, 0o700);
  const window = await execute('xwininfo', ['-name', windowTitle], { env, timeout: 5000 });
  assert.match(window.stdout, /Map State: IsViewable/);

  assert.equal(existsSync(externalParent), false);
  const refused = await command(openArgs('explicit-path-smoke', ['--profile', external]));
  assert.equal(refused.status, 1);
  assert.equal(agentBrowserFailureReason(refused, true), reason);
  assert.equal(existsSync(externalParent), false);
  console.log('Managed parent mode 0700, synthetic window present, external parent_missing preserved');
} finally {
  if (existsSync(pidFile)) {
    await command(['--json', '--session', profile, 'close'], 5000);
    if (existsSync(pidFile)) {
      await command(['--json', '--session', 'explicit-path-smoke', 'close'], 5000);
    }
  }
  for (const socket of cdp.clients) socket.terminate();
  cdp.close();
  server.close();
  if (display?.pid && display.exitCode === null) {
    display.kill();
    await once(display, 'exit');
  }
  for (let attempt = 0; attempt < 40 && existsSync(pidFile); attempt++) await delay(100);
  assert.equal(existsSync(pidFile), false, 'fixture runtime host did not exit');
  rmSync(root, { recursive: true, force: true });
}
