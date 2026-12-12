const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { createRequire } = require('node:module');
const serviceRequest = require('../packages/client/src/service-request.js');

const dashboard = path.resolve(__dirname, '../packages/dashboard');
const ts = createRequire(path.join(dashboard, 'package.json'))('typescript');

function loadDashboardModule(relativePath, dependencies = {}) {
  const filename = path.join(dashboard, 'src', relativePath);
  const { outputText } = ts.transpileModule(fs.readFileSync(filename, 'utf8'), {
    fileName: filename,
    compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
  });
  const module = { exports: {} };
  new Function('require', 'module', 'exports', outputText)(name => {
    assert.ok(Object.hasOwn(dependencies, name), `Unexpected dependency ${name}`);
    return dependencies[name];
  }, module, module.exports);
  return module.exports;
}

// Commit viewport effects after each render and reconcile the iframe by key.
// This fixture exercises the source component and real request serialization
// without starting a browser, provider, or dashboard server.
function mountFixture() {
  const requests = [];
  const hooks = [];
  let cursor, effects, dirty, frame, failure, pendingFocus;
  const origin = 'https://dashboard.test';
  global.window = { location: { origin, href: origin + '/' } };
  global.fetch = async (url, options) => {
    assert.equal(String(url), origin + '/api/service/request');
    assert.equal(options.headers.authorization, undefined);
    const request = JSON.parse(options.body);
    requests.push(request);
    if (request.action === 'view_focus' && pendingFocus) await pendingFocus;
    if (failure) return Response.json({ success: false, error: failure.code, failure }, { status: 403 });
    return Response.json({ success: true, data: {
      handoffId: request.params.targetId,
      handoffUrl: '/remote-view/' + request.params.targetId,
      operatorVisible: { state: 'ready' },
    } });
  };

  const react = {
    useRef(value) {
      return hooks[cursor++] ??= { current: value };
    },
    useState(initial) {
      const index = cursor++;
      if (!(index in hooks)) hooks[index] = initial;
      return [hooks[index], next => {
        const value = typeof next === 'function' ? next(hooks[index]) : next;
        if (!Object.is(hooks[index], value)) {
          hooks[index] = value;
          dirty = true;
        }
      }];
    },
    useEffect(effect, deps) {
      const index = cursor++;
      if (!hooks[index] || deps.some((value, i) => !Object.is(value, hooks[index][i]))) {
        hooks[index] = deps;
        effects.push(effect);
      }
    },
  };
  const jsx = (type, props, key) => ({ type, props, key });
  const { NativeTaskViewport } = loadDashboardModule('components/native-task-viewport.tsx', {
    react,
    'react/jsx-runtime': { jsx, jsxs: jsx },
    '@agent-browser/client/service-request': serviceRequest,
    '@/lib/workspace-focus-request': loadDashboardModule('lib/workspace-focus-request.ts'),
  });

  return {
    requests,
    pauseFocus() {
      let release;
      pendingFocus = new Promise(resolve => { release = resolve; });
      return release;
    },
    denyFocus() {
      failure = {
        schemaVersion: 'agent-browser.service-failure-recourse.v1',
        code: 'operator_focus_authority_required',
        axis: 'profile_access',
        phase: 'ingress_validation',
        effectState: 'no_effect',
        retryDisposition: 'inspect_before_retry',
        recommendedAction: 'inspect_operator_focus_authority',
        reuseAllowed: false,
      };
    },
    async render(props) {
      for (let pass = 0; pass < 12; pass++) {
        cursor = 0;
        effects = [];
        dirty = false;
        const viewport = NativeTaskViewport(props);
        this.state = viewport.props['data-native-task-state'];
        this.failure = viewport.props['data-native-task-failure'];
        const child = viewport.props.children;
        if (child.type === 'iframe') {
          if (frame && frame.key !== child.key) {
            frame.isConnected = false;
            frame = undefined;
          }
          frame ??= { key: child.key, loads: 0, isConnected: true };
          if (frame.src !== child.props.src) frame.loads++;
          frame.src = child.props.src;
          frame.onLoad = child.props.onLoad;
        } else {
          if (frame) frame.isConnected = false;
          frame = undefined;
        }
        for (const effect of effects) effect();
        await new Promise(setImmediate);
        if (!dirty) return frame;
      }
      assert.fail('Viewport did not settle');
    },
  };
}

const alpha = { browserId: 'browser:one', sessionName: 'owned-session', targetId: 'alpha', displayAllocationId: 'display:one' };
const beta = { ...alpha, targetId: 'beta' };
const actions = fixture => fixture.requests.map(request => request.action);

function loadViewer(frame, ready = true) {
  frame.contentWindow = { location: { href: frame.src } };
  frame.contentDocument = { body: { id: ready ? 'viewer' : 'error', dataset: { workspace: 'true' } } };
  frame.onLoad({ currentTarget: frame });
}

async function run() {
  const fixture = mountFixture();
  const original = await fixture.render({ target: alpha });
  loadViewer(original);
  const focused = await fixture.render({ target: beta });
  assert.deepEqual(actions(fixture), ['remote_view_open', 'view_focus']);
  assert.equal(focused, original);
  assert.equal(focused.src, 'https://dashboard.test/remote-view/alpha');
  assert.equal(focused.loads, 1);
  const direct = fixture.requests[1];
  assert.equal(direct.browserId, beta.browserId);
  assert.equal(direct.sessionName, beta.sessionName);
  assert.deepEqual(direct.params, {
    targetId: beta.targetId, displayAllocationId: beta.displayAllocationId,
    maximize: true, operatorFocus: true,
  });
  await fixture.render({ target: { ...beta } });
  assert.equal(fixture.requests.length, 2);

  for (const changedBinding of [
    { displayAllocationId: 'display:two' },
    { browserId: 'browser:two' },
    { sessionName: 'another-session' },
  ]) {
    const different = mountFixture();
    const first = await different.render({ target: alpha });
    loadViewer(first);
    const replacement = await different.render({ target: { ...beta, ...changedBinding } });
    assert.deepEqual(actions(different), ['remote_view_open', 'remote_view_open']);
    assert.notEqual(replacement, first);
  }

  for (const observedFailure of [false, true]) {
    const stale = mountFixture();
    const first = await stale.render({ target: alpha });
    if (observedFailure) {
      loadViewer(first, false);
      assert.equal(await stale.render({ target: alpha }), undefined);
      assert.equal(stale.failure, 'viewer-page');
    }
    await stale.render({ target: beta });
    assert.deepEqual(actions(stale), ['remote_view_open', 'remote_view_open']);
  }

  const expired = mountFixture();
  const retained = await expired.render({ target: alpha });
  loadViewer(retained);
  assert.equal(await expired.render({ target: null, unverifiedTarget: alpha }), retained);
  assert.equal(await expired.render({ target: null, unverifiedTarget: beta }), undefined);
  assert.deepEqual(actions(expired), ['remote_view_open']);
  await expired.render({ target: beta });
  assert.deepEqual(actions(expired), ['remote_view_open', 'remote_view_open']);

  const denied = mountFixture();
  loadViewer(await denied.render({ target: alpha }));
  denied.denyFocus();
  await denied.render({ target: beta });
  assert.deepEqual(actions(denied), ['remote_view_open', 'view_focus']);
  assert.equal(denied.state, 'failed');
  assert.equal(denied.failure, 'operator-access');

  const queued = mountFixture();
  const mounted = await queued.render({ target: alpha });
  loadViewer(mounted);
  assert.equal(await queued.render({ target: alpha }), mounted);
  const release = queued.pauseFocus();
  assert.equal(await queued.render({ target: beta }), mounted);
  const gamma = { ...alpha, targetId: 'gamma' };
  assert.equal(await queued.render({ target: gamma }), mounted);
  assert.deepEqual(actions(queued), ['remote_view_open', 'view_focus']);
  loadViewer(mounted, false);
  release();
  const reopened = await queued.render({ target: gamma });
  assert.deepEqual(actions(queued), ['remote_view_open', 'view_focus', 'remote_view_open']);
  assert.equal(reopened.src, 'https://dashboard.test/remote-view/gamma');
}

run().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
