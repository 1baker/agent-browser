#!/usr/bin/env node
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, chmodSync, existsSync, linkSync, mkdtempSync, mkdirSync, readFileSync,
  renameSync, symlinkSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { developmentRuntimeDescriptor, installDevelopmentRuntime,
  publishDevelopmentRuntimeIngress, renderDevelopmentUnits } from './lib/development-runtime.js';
import { assertOutsideClientCgroups, developmentUnitRetirementMatches, finishDevelopmentTransition, inspectDevelopmentTransition, passiveSocketOwnershipMatches,
  transitionDevelopmentRuntime, createDevelopmentTransitionEffects,
  originalHostStillPresent, probePassiveStreamPorts, readDevelopmentTransitionRequest, validateDevelopmentTransitionRequest,
  retainedProfileDatabaseMatches, waitForRetiredStreamPorts, waitForStartedPassiveSuccessor } from './lib/development-runtime-transition.js';
import { assertDevelopmentPublication, developmentDrainPath } from './lib/development-runtime-drain.js';
import { captureRetainedContinuity, retainedTargetEvidence } from './lib/development-runtime-continuity.js';

const root = mkdtempSync(join(tmpdir(), 'ab-dev-transition-'));
const browser = join(root, 'chrome');
const binary = join(root, 'candidate');
writeFileSync(browser, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
writeFileSync(binary, '#!/bin/sh\necho "agent-browser 0.28.0-fixture"\n', { mode: 0o700 });
const env = { PATH: '/usr/bin:/bin', AGENT_BROWSER_DEV_USER_HOME: join(root, 'home'),
  AGENT_BROWSER_DEV_RUNTIME_DIR: join(root, 'run'), AGENT_BROWSER_DEV_OPERATOR_USER: 'fixture',
  AGENT_BROWSER_DEV_BROWSER_EXECUTABLE: browser, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '1' };
const descriptor = developmentRuntimeDescriptor(env);
try {
  const drain = join(descriptor.stateDir, 'runtime-adoption', 'admission-drain.json');
  mkdirSync(join(descriptor.stateDir, 'runtime-adoption'), { recursive: true, mode: 0o700 });
  writeFileSync(drain, '{}', { mode: 0o600 });
  assert.throws(() => installDevelopmentRuntime({ binary, env, activate: false,
    snapshotProduction: () => ({}), verifyProduction: () => {} }), /development_transition_drain_held/);
  console.log('PASS: ordinary publisher refuses an existing admission drain');

  let cases = 1;
  const scenario = (name, run) => {
    const selectedEnv = { ...env, AGENT_BROWSER_DEV_USER_HOME: join(root, name) };
    const descriptor = developmentRuntimeDescriptor(selectedEnv);
    const request = { schemaVersion: 'agent-browser.dev-retained-transition.v1', transactionId: name,
      candidateBinary: binary, candidateSha256: 'a'.repeat(64),
      candidateGenerationId: `0.28.0-${'a'.repeat(12)}`, expectedGenerationId: 'old-generation',
      expectedHostSourceCommit: 'b'.repeat(40),
      host: { pid: 42, startToken: 'linux:00000000-0000-0000-0000-000000000000:42', sha256: 'b'.repeat(64) },
      retained: [{ pid: 43, startToken: 'linux:00000000-0000-0000-0000-000000000000:43',
        sha256: 'c'.repeat(64), profile: join(root, 'owned-profile') }] };
    const calls = [];
    const effects = Object.fromEntries(['validateCandidate', 'assertOriginal', 'stopClients',
      'retireOriginal', 'assertRetired', 'assertRetained', 'reloadUnits', 'startHost', 'assertStartable',
      'waitForRetiredStreamPorts',
      'assertPassiveStartupSupported', 'assertSuccessorPassive'].map((key) => [key, () => calls.push(key)]));
    const previousIngress = JSON.stringify({ schemaVersion: 'agent-browser.runtime-host-ingress.v1', revision: 3,
      bootEpoch: 'linux:00000000-0000-0000-0000-000000000000', activeTransactionId: null,
      selectedBackend: { pid: 42 }, candidateBackend: null, fallbackBackend: null });
    const successor = { pid: 44, invocationId: 'd'.repeat(32), hostId: 'runtime-host:44', startToken: 'linux:00000000-0000-0000-0000-000000000000:44',
      sha256: request.candidateSha256, socketDir: descriptor.socketDir, socketIdentity: 'unix:100:200',
      executablePath: join(descriptor.generations, request.candidateGenerationId, 'bin', 'agent-browser') };
    mkdirSync(descriptor.stateDir, { recursive: true, mode: 0o700 });
    writeFileSync(descriptor.runtimeHostIngressState, previousIngress, { mode: 0o600 });
    effects.withLegacyWriterExclusion = (_, __, operation) => operation(() => {});
    effects.startHost = () => { calls.push('startHost'); return { ...successor }; };
    effects.pinStartPlan = () => ({
      previousIngress, lanes: [{ session: descriptor.laneSession, streamPort: descriptor.laneStreamPort }],
    });
    effects.readPublishedPlan = () => [];
    effects.waitForSuccessor = () => { calls.push('waitForSuccessor'); return { ...successor }; };
    effects.assertSuccessor = () => { calls.push('assertSuccessor'); return { ...successor }; };
    effects.publishSuccessorIngress = (_, selected, observed, plan, ingressGuard) => {
      calls.push('publishSuccessorIngress');
      return publishDevelopmentRuntimeIngress({ descriptor: selected, generationId: request.candidateGenerationId,
        generationBinary: observed.executablePath, sha256: observed.sha256, successor: observed,
        expectedPrevious: plan.previousIngress, ingressGuard });
    };
    effects.assertIngressSelected = (_, selected, observed, ingress) => {
      calls.push('assertIngressSelected');
      assert.deepEqual(JSON.parse(readFileSync(selected.runtimeHostIngressState, 'utf8')), ingress);
      assert.equal(ingress.selectedBackend.pid, observed.pid);
    };
    effects.publish = (_, selected, guard) => {
      calls.push('publish');
      assertDevelopmentPublication(selected, guard);
      const codec = JSON.parse(readFileSync(developmentDrainPath(selected), 'utf8'));
      assert.deepEqual(Object.keys(codec).sort(), ['schemaVersion', 'transactionId',
        'candidateGenerationId', 'transactionRevision', 'recordedAt'].sort());
      assert.equal(codec.schemaVersion, 'agent-browser.runtime-adoption.v1');
      assert.equal(codec.transactionId, name);
      assert.equal(codec.transactionRevision, 1);
      return { generation: { generationId: request.candidateGenerationId, sha256: request.candidateSha256 } };
    };
    const deadline = { expiresAt: Date.now() + 300000, now: Date.now };
    const execute = () => transitionDevelopmentRuntime({ request, env: selectedEnv, effects, deadline });
    const inspect = () => inspectDevelopmentTransition({ transactionId: name, env: selectedEnv });
    const finish = () => finishDevelopmentTransition({ transactionId: name, env: selectedEnv, effects, deadline });
    run({ request, descriptor, effects, calls, execute, inspect, finish, selectedEnv, successor, deadline });
    cases++;
    console.log(`PASS: ${name}`);
  };

  scenario('selected-deadline-crossed-by-retired-port-wait', ({ execute, finish, effects, calls, descriptor, deadline, inspect }) => {
    let now = 1000;
    deadline.expiresAt = 2000;
    deadline.now = () => now;
    execute();
    effects.waitForRetiredStreamPorts = () => { now += 10000; };
    assert.throws(finish, /selected_deadline_expired/);
    assert(!calls.includes('startHost'));
    assert(!calls.includes('publishSuccessorIngress'));
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.notEqual(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
  });

  for (const boundary of ['validateCandidate', 'stopClients', 'retireOriginal', 'publish']) {
    scenario(`expiry-after-${boundary}-never-continues`, ({ execute, effects, calls, descriptor, deadline }) => {
      let now = Date.now();
      deadline.expiresAt = now + 10000;
      deadline.now = () => now;
      const original = effects[boundary];
      effects[boundary] = (...args) => { const result = original(...args); now += 10001; return result; };
      assert.throws(execute, /selected_deadline_expired/);
      const order = ['stopClients', 'retireOriginal', 'publish'];
      const index = boundary === 'validateCandidate' ? -1 : order.indexOf(boundary);
      for (const later of order.slice(index + 1)) assert(!calls.includes(later), later);
      if (boundary !== 'validateCandidate') assert(existsSync(developmentDrainPath(descriptor)));
      assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
    });
  }
  for (const boundary of ['assertStartable', 'reloadUnits', 'startHost', 'waitForSuccessor', 'publishSuccessorIngress']) {
    scenario(`finish-expiry-after-${boundary}-keeps-partial-journal`, ({ execute, finish, effects, calls, descriptor, deadline, inspect }) => {
      let now = Date.now();
      deadline.expiresAt = now + 10000;
      deadline.now = () => now;
      execute();
      const original = effects[boundary];
      effects[boundary] = (...args) => { const result = original(...args); now += 10001; return result; };
      assert.throws(finish, /selected_deadline_expired/);
      const order = ['reloadUnits', 'startHost', 'waitForSuccessor', 'publishSuccessorIngress'];
      const index = boundary === 'assertStartable' ? -1 : order.indexOf(boundary);
      for (const later of order.slice(index + 1)) assert(!calls.includes(later), later);
      assert(existsSync(developmentDrainPath(descriptor)));
      assert.notEqual(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
      assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
    });
  }
  scenario('missing-deadline-refuses-before-effects', ({ request, selectedEnv, effects, calls }) => {
    assert.throws(() => transitionDevelopmentRuntime({ request, env: selectedEnv, effects }), /selected_deadline_required/);
    assert.deepEqual(calls, []);
  });
  scenario('finish-cannot-extend-selected-deadline', ({ execute, request, selectedEnv, effects, deadline }) => {
    execute();
    assert.throws(() => finishDevelopmentTransition({ transactionId: request.transactionId, env: selectedEnv, effects,
      deadline: { expiresAt: deadline.expiresAt + 1000 } }), /deadline_context_changed/);
  });

  for (const entry of ['transition', 'finish']) {
    scenario(`unbound-adapter-refused-before-${entry}-qualification`, ({ request, selectedEnv, effects, calls, execute, deadline }) => {
      if (entry === 'finish') execute();
      calls.length = 0;
      // Disposable functions simulate a supplied adapter whose closure has its
      // own later deadline. Real mode must not accept an unbound adapter.
      const realModeEnv = { ...selectedEnv, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '0' };
      assert.throws(() => entry === 'transition'
        ? transitionDevelopmentRuntime({ request, env: realModeEnv, effects, deadline })
        : finishDevelopmentTransition({ transactionId: request.transactionId, env: realModeEnv, effects, deadline }),
      /effect_deadline_context_unbound/);
      assert.deepEqual(calls, []);
    });
  }

  for (const entry of ['transition', 'finish']) {
    scenario(`real-adapter-later-deadline-refused-before-${entry}`, ({ request, selectedEnv, execute, deadline, descriptor }) => {
      if (entry === 'finish') execute();
      const realModeEnv = { ...selectedEnv, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '0' };
      // Factory construction is pure: no realm/process inspection or real method
      // invocation. Its opaque binding must fail before those can be reached.
      const effects = createDevelopmentTransitionEffects(realModeEnv, { expiresAt: deadline.expiresAt + 60000 });
      assert(Object.isFrozen(effects));
      assert.throws(() => entry === 'transition'
        ? transitionDevelopmentRuntime({ request, env: realModeEnv, effects, deadline })
        : finishDevelopmentTransition({ transactionId: request.transactionId, env: realModeEnv, effects, deadline }),
      /effect_deadline_context_changed/);
      if (entry === 'transition') assert(!existsSync(developmentDrainPath(descriptor)));
    });
  }

  scenario('real-methods-cannot-be-relabelled-as-disposable-effects', ({ request, selectedEnv, deadline }) => {
    const effects = createDevelopmentTransitionEffects({ ...selectedEnv, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '0' }, deadline);
    assert.throws(() => transitionDevelopmentRuntime({ request, env: selectedEnv, effects: { ...effects }, deadline }),
      /effect_deadline_context_unbound/);
    assert.throws(() => transitionDevelopmentRuntime({ request, env: selectedEnv, effects, deadline }),
      /effect_environment_context_changed/);
  });

  for (const entry of ['transition', 'finish']) {
    for (const shape of ['inherited', 'forwarded']) {
      scenario(`${shape}-real-method-checks-active-${entry}-context`, ({ request, selectedEnv, execute, deadline, descriptor }) => {
        if (entry === 'finish') execute();
        let armed = false;
        const real = createDevelopmentTransitionEffects({ ...selectedEnv, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '0' }, {
          expiresAt: deadline.expiresAt + 60000,
          now: () => { if (armed) throw new Error('fixture_real_method_reached'); return Date.now(); },
        });
        const effects = shape === 'inherited' ? Object.create(real)
          : Object.fromEntries(Object.entries(real).map(([name, method]) => [name, (...args) => method(...args)]));
        armed = true; // Sentinel stops the predecessor before realm inspection or real work.
        assert.throws(() => entry === 'transition'
          ? transitionDevelopmentRuntime({ request, env: selectedEnv, effects, deadline })
          : finishDevelopmentTransition({ transactionId: request.transactionId, env: selectedEnv, effects, deadline }),
        /effect_deadline_context_changed/);
        assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
        // Outside orchestration, direct use retains the adapter's own context;
        // the sentinel proves entry without allowing any real qualification.
        assert.throws(() => real.assertOriginal(), /fixture_real_method_reached/);
      });
    }
  }

  scenario('nested-orchestration-cannot-replace-active-deadline', ({ request, selectedEnv, effects, execute, deadline, descriptor }) => {
    effects.assertOriginal = () => transitionDevelopmentRuntime({ request, env: selectedEnv,
      deadline: { expiresAt: deadline.expiresAt + 60000 }, effects: {} });
    assert.throws(execute, /effect_deadline_context_changed/);
    assert(!existsSync(developmentDrainPath(descriptor)));
  });

  let deferredContextCheck;
  scenario('deferred-forwarding-retains-selected-context-after-return', ({ selectedEnv, effects, execute, deadline }) => {
    let armed = false;
    const real = createDevelopmentTransitionEffects({ ...selectedEnv, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '0' }, {
      expiresAt: deadline.expiresAt + 60000,
      now: () => { if (armed) throw new Error('fixture_real_method_reached'); return Date.now(); },
    });
    armed = true;
    effects.assertOriginal = () => {
      deferredContextCheck = Promise.resolve().then(() => {
        assert.throws(() => real.assertOriginal(), /effect_deadline_context_changed/);
      });
      throw new Error('fixture_orchestration_stopped');
    };
    assert.throws(execute, /fixture_orchestration_stopped/);
    assert.throws(() => real.assertOriginal(), /fixture_real_method_reached/,
      'unrelated direct use must not inherit a completed orchestration');
  });
  await deferredContextCheck;

  scenario('ordered-drain-held', ({ execute, calls, descriptor, inspect }) => {
    assert.equal(execute().state, 'PUBLISHED_DRAIN_HELD');
    assert.deepEqual(calls, ['assertOriginal', 'assertPassiveStartupSupported', 'validateCandidate',
      'assertOriginal', 'stopClients', 'assertOriginal', 'retireOriginal', 'assertRetired', 'assertRetained',
      'publish', 'assertRetired', 'assertRetained']);
    assert.equal(inspect().state, 'PUBLISHED_DRAIN_HELD');
    assert(existsSync(developmentDrainPath(descriptor)));
    assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
    assert.throws(execute, /drain_held/);
  });
  const graceful = ({ request, effects, calls }) => {
    request.retirementMode = 'graceful-exit';
    request.continuity = { targetIds: ['original-target'],
      historyFiles: [{ path: join(root, 'original-once.json'), sha256: 'e'.repeat(64) }] };
    effects.withLegacyWriterExclusion = () => assert.fail('graceful mode cannot claim a legacy hold');
    effects.captureContinuity = () => {
      calls.push('captureContinuity');
      return { targetIds: ['original-target'], histories: [{ sha256: 'e'.repeat(64) }] };
    };
    effects.assertContinuityCurrent = () => {};
    mkdirSync(request.retained[0].profile, { recursive: true, mode: 0o700 });
  };
  scenario('explicit-graceful-mode-checks-original-continuity', (fixture) => {
    graceful(fixture);
    const { execute, calls, inspect, finish } = fixture;
    assert.equal(execute().state, 'PUBLISHED_DRAIN_HELD');
    assert.equal(calls.filter((name) => name === 'retireOriginal').length, 1);
    const retirement = calls.indexOf('retireOriginal');
    assert.deepEqual(calls.slice(retirement - 3, retirement),
      ['assertRetained', 'captureContinuity', 'assertRetained']);
    assert(calls.slice(retirement + 1, calls.indexOf('publish')).includes('captureContinuity'));
    assert.equal(inspect().retirementMode, 'graceful-exit');
    assert.equal(finish().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
  });
  scenario('graceful-shutdown-history-drift-holds-before-publication', (fixture) => {
    graceful(fixture);
    const { execute, effects, calls, inspect, descriptor } = fixture;
    effects.retireOriginal = () => {
      calls.push('retireOriginal');
      effects.captureContinuity = () => ({ histories: [{ sha256: 'f'.repeat(64) }] });
    };
    assert.throws(execute, /continuity_changed/);
    assert(!calls.includes('publish'));
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.throws(execute, /drain_held/);
    assert.equal(calls.filter((name) => name === 'retireOriginal').length, 1);
  });
  scenario('graceful-target-unavailable-holds-before-signal', (fixture) => {
    graceful(fixture);
    const { execute, effects, calls, inspect } = fixture;
    effects.captureContinuity = () => { throw new Error('retained_target_unavailable'); };
    assert.throws(execute, /retained_target_unavailable/);
    assert(!calls.includes('retireOriginal'));
    assert(!calls.includes('publish'));
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
  });
  scenario('graceful-original-checkpoint-required-at-finish', (fixture) => {
    graceful(fixture);
    const { execute, effects, finish, calls } = fixture;
    execute();
    effects.captureContinuity = () => ({ targetIds: ['replacement-target'] });
    assert.throws(finish, /continuity_changed/);
    assert(!calls.includes('startHost'));
  });
  scenario('graceful-missing-private-checkpoint-never-resumes', (fixture) => {
    graceful(fixture);
    const { execute, finish, calls } = fixture;
    const result = execute();
    renameSync(join(result.journal, 'retained-continuity.json'), join(result.journal, 'saved-original-continuity.json'));
    assert.throws(finish, /ENOENT/);
    assert(!calls.includes('startHost'));
  });
  scenario('graceful-continuity-drift-during-publication-keeps-drain', (fixture) => {
    graceful(fixture);
    const { execute, effects, inspect, descriptor } = fixture;
    const publish = effects.publish;
    effects.publish = (...args) => {
      const result = publish(...args);
      effects.captureContinuity = () => ({ targetIds: ['replacement-after-publication'] });
      return result;
    };
    assert.throws(execute, /continuity_changed/);
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
    assert(existsSync(developmentDrainPath(descriptor)));
  });
  scenario('release-uses-local-readback-under-ingress-lock', (fixture) => {
    graceful(fixture);
    const { execute, finish, effects } = fixture;
    let underIngress = false;
    const capture = effects.captureContinuity;
    effects.captureContinuity = (...args) => {
      assert(!underIngress, 'network observation must precede the ingress lock');
      return capture(...args);
    };
    effects.assertSuccessorPassive = () => { underIngress = true; };
    effects.assertContinuityCurrent = () => assert(underIngress);
    execute();
    assert.equal(finish().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
  });
  scenario('graceful-mode-is-never-an-inferred-fallback', ({ request }) => {
    assert.throws(() => validateDevelopmentTransitionRequest({ ...request,
      retirementMode: 'graceful-exit' }), /request_invalid/);
    assert.throws(() => validateDevelopmentTransitionRequest({ ...request,
      retirementMode: 'typo' }), /request_invalid/);
  });
  scenario('continuity-selector-and-live-target-refusals', (fixture) => {
    graceful(fixture);
    const { request } = fixture;
    for (const value of [
      { ...request.continuity, targetIds: [] },
      { ...request.continuity, targetIds: ['duplicate', 'duplicate'] },
      { ...request.continuity, historyFiles: [] },
      { ...request.continuity, historyFiles: [{ path: request.retained[0].profile + '/Cookies', sha256: 'e'.repeat(64) }] },
      { ...request.continuity, ready: true },
    ]) assert.throws(() => validateDevelopmentTransitionRequest({ ...request, continuity: value }), /request_invalid/);
    for (const rows of [[], [{ id: 'original-target', type: 'worker', url: 'https://example.test' }],
      [{ id: 'original-target', type: 'page', url: 'x' }, { id: 'original-target', type: 'page', url: 'x' }]]) {
      assert.throws(() => retainedTargetEvidence(['original-target'], rows), /retained_target_unproven/);
    }
    for (const alias of [request.retained[0].profile + '/.', request.retained[0].profile + '/']) {
      assert.throws(() => validateDevelopmentTransitionRequest({ ...request,
        retained: [{ ...request.retained[0], profile: alias }] }), /request_invalid/);
    }
  });
  scenario('continuity-history-exact-bytes-without-content-projection', (fixture) => {
    graceful(fixture);
    const { request } = fixture;
    const path = join(root, 'private-unknown-once.json');
    const bytes = '{"once":"UNKNOWN","oldUsed":2,"left":0}\n';
    writeFileSync(path, bytes, { mode: 0o600 });
    request.continuity.historyFiles = [{ path, sha256: createHash('sha256').update(bytes).digest('hex') }];
    const inventory = [{ id: 'original-target', type: 'page', url: 'https://example.test/private' }];
    const observation = () => ({ inventory, endpoint: { port: 54321, browserPath: '/devtools/browser/fixture', inode: '42' } });
    const evidence = captureRetainedContinuity(request, observation);
    assert.equal(evidence.histories[0].sha256, request.continuity.historyFiles[0].sha256);
    assert(!JSON.stringify(evidence).includes('UNKNOWN'));
    assert(!JSON.stringify(evidence).includes('https://'));
    const alias = join(root, 'profile-alias');
    symlinkSync(request.retained[0].profile, alias);
    assert.throws(() => captureRetainedContinuity({ ...request,
      retained: [{ ...request.retained[0], profile: alias }] }, () => assert.fail('profile alias must refuse before metadata I/O')),
    /retained_profile_unproven/);
    writeFileSync(path, '{"once":"unused"}');
    assert.throws(() => captureRetainedContinuity(request, observation), /history_file_changed/);
    writeFileSync(path, bytes);
    chmodSync(path, 0o644);
    const publicParent = join(root, 'public-history-parent');
    mkdirSync(publicParent, { mode: 0o755 });
    const publicFile = join(publicParent, 'not-private.json');
    writeFileSync(publicFile, bytes, { mode: 0o644 });
    assert.throws(() => captureRetainedContinuity({ ...request,
      continuity: { ...request.continuity, historyFiles: [{ path: publicFile,
        sha256: request.continuity.historyFiles[0].sha256 }] } }, observation), /history_file_unproven/);
    chmodSync(path, 0o600);
    const original = captureRetainedContinuity(request, observation);
    renameSync(path, path + '.saved');
    writeFileSync(path, bytes, { mode: 0o600 });
    assert.notDeepEqual(captureRetainedContinuity(request, observation), original,
      'replaced inode with identical bytes is distinct continuity');
    const changed = retainedTargetEvidence(['original-target'], [{ ...inventory[0], url: 'https://example.test/other' }]);
    assert.notDeepEqual(changed, original.targets);
  });
  scenario('private-parent-allows-unchanged-atomic-ledger-replacement', (fixture) => {
    graceful(fixture);
    const { request, effects, execute, calls } = fixture;
    const path = join(root, 'atomic-once-ledger.json');
    const bytes = '{"used":2,"pending":"UNKNOWN"}\n';
    writeFileSync(path, bytes, { mode: 0o664 });
    request.continuity.historyFiles = [{ path, sha256: createHash('sha256').update(bytes).digest('hex') }];
    effects.captureContinuity = () => captureRetainedContinuity(request, () => ({
      inventory: [{ id: 'original-target', type: 'page', url: 'https://example.test' }],
      endpoint: { port: 54321, browserPath: '/devtools/browser/fixture', inode: '42' },
    }));
    effects.retireOriginal = () => {
      calls.push('retireOriginal');
      renameSync(path, path + '.original');
      writeFileSync(path, bytes, { mode: 0o664 });
    };
    assert.equal(execute().state, 'PUBLISHED_DRAIN_HELD');
    assert.equal(calls.filter((name) => name === 'retireOriginal').length, 1);
  });
  scenario('private-parent-refuses-public-mode-hardlink-and-symlink', (fixture) => {
    graceful(fixture);
    const { request } = fixture;
    const directory = join(root, 'private-history-boundaries');
    mkdirSync(directory, { mode: 0o700 });
    const path = join(directory, 'ledger.json'), bytes = '{"used":2}';
    writeFileSync(path, bytes, { mode: 0o664 });
    const observe = () => ({ inventory: [{ id: 'original-target', type: 'page', url: 'https://example.test' }],
      endpoint: { port: 54321, browserPath: '/devtools/browser/fixture', inode: '42' } });
    const selected = (file) => ({ ...request, continuity: { ...request.continuity,
      historyFiles: [{ path: file, sha256: createHash('sha256').update(bytes).digest('hex') }] } });
    captureRetainedContinuity(selected(path), observe);
    chmodSync(directory, 0o755);
    assert.throws(() => captureRetainedContinuity(selected(path), observe), /history_file_unproven/);
    chmodSync(directory, 0o700);
    linkSync(path, join(directory, 'public-alias.json'));
    assert.throws(() => captureRetainedContinuity(selected(path), observe), /history_file_unproven/);
    const symlink = join(root, 'history-parent-alias');
    symlinkSync(directory, symlink);
    assert.throws(() => captureRetainedContinuity(selected(join(symlink, 'ledger.json')), observe), /history_file_unproven/);
  });
  for (const change of ['parent', 'content', 'special-mode']) {
    scenario(`atomic-ledger-replacement-refuses-${change}-drift`, (fixture) => {
      graceful(fixture);
      const { request, effects, execute, calls, inspect } = fixture;
      const parent = join(root, 'ledger-' + change);
      mkdirSync(parent, { mode: 0o700 });
      const path = join(parent, 'ledger.json'), bytes = '{"once":"UNKNOWN"}';
      writeFileSync(path, bytes, { mode: 0o664 });
      request.continuity.historyFiles = [{ path, sha256: createHash('sha256').update(bytes).digest('hex') }];
      effects.captureContinuity = () => captureRetainedContinuity(request, () => ({
        inventory: [{ id: 'original-target', type: 'page', url: 'https://example.test' }],
        endpoint: { port: 54321, browserPath: '/devtools/browser/fixture', inode: '42' },
      }));
      effects.retireOriginal = () => {
        calls.push('retireOriginal');
        if (change === 'parent') { renameSync(parent, parent + '.original'); mkdirSync(parent, { mode: 0o700 }); }
        else if (change === 'special-mode') chmodSync(parent, 0o1700);
        else renameSync(path, path + '.original');
        writeFileSync(path, change === 'content' ? '{"once":"unused"}' : bytes, { mode: 0o664 });
      };
      assert.throws(execute, /continuity_changed|history_file_changed/);
      assert(!calls.includes('publish'));
      assert.equal(inspect().state, 'RECOVERY_REQUIRED');
    });
  }
  scenario('native-history-refuses-nonempty-or-unqualified-wal', (fixture) => {
    graceful(fixture);
    const { request } = fixture;
    const parent = join(root, 'sqlite-history');
    mkdirSync(parent, { mode: 0o700 });
    const path = join(parent, 'runtime.sqlite3'), bytes = 'selected main bytes';
    writeFileSync(path, bytes, { mode: 0o600 });
    request.continuity.historyFiles = [{ path, sha256: createHash('sha256').update(bytes).digest('hex') }];
    const observe = () => ({ inventory: [{ id: 'original-target', type: 'page', url: 'https://example.test' }],
      endpoint: { port: 54321, browserPath: '/devtools/browser/fixture', inode: '42' } });
    captureRetainedContinuity(request, observe); // no WAL
    writeFileSync(path + '-wal', '', { mode: 0o600 });
    captureRetainedContinuity(request, observe); // empty WAL
    writeFileSync(path + '-wal', 'committed record');
    assert.throws(() => captureRetainedContinuity(request, observe), /history_wal_unqualified/);
    rmSync(path + '-wal');
    symlinkSync(path, path + '-wal');
    assert.throws(() => captureRetainedContinuity(request, observe), /history_wal_unqualified/);
  });
  scenario('closed-target-observer-uses-only-original-owned-listener', () => {
    // A Python HTTP fixture owns its own listener and synthetic profile marker.
    // This exercises the real observer without Chrome, a service or a native task.
    const script = `
import hashlib, http.server, json, os, pathlib, subprocess, sys, threading
root = pathlib.Path(sys.argv[3]) / 'listener-fixture'
root.mkdir(mode=0o700)
profile = root / 'synthetic-profile'
profile.mkdir(mode=0o700)
history = root / 'once.json'
history.write_text('{"status":"UNKNOWN"}')
history.chmod(0o600)
seen, mode = [], ['normal']
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        seen.append(self.path)
        if mode[0] == 'redirect':
            self.send_response(302)
            self.send_header('Location', '/unapproved')
            self.end_headers()
            return
        if mode[0] == 'changed':
            (profile / 'DevToolsActivePort').write_text(str(server.server_port) + '\\n/devtools/browser/changed\\n')
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps([{'id':'original-target','type':'page','url':'https://example.test/private'}]).encode())
server = http.server.HTTPServer(('127.0.0.1',0), Handler)
thread = threading.Thread(target=server.serve_forever,daemon=True)
thread.start()
(profile / 'DevToolsActivePort').write_text(str(server.server_port) + '\\n/devtools/browser/fixture\\n')
stat = pathlib.Path('/proc/self/stat').read_text()
ticks = stat[stat.rindex(')')+2:].split()[19]
boot = pathlib.Path('/proc/sys/kernel/random/boot_id').read_text().strip()
request = {'retained':[{'pid':os.getpid(),'profile':str(profile),'startToken':'linux:'+boot+':'+ticks,
    'sha256':hashlib.sha256(pathlib.Path('/proc/self/exe').read_bytes()).hexdigest()}],
    'continuity':{'targetIds':['original-target'],'historyFiles':[{'path':str(history),
        'sha256':hashlib.sha256(history.read_bytes()).hexdigest()}]}}
success = "const {captureRetainedContinuity,assertRetainedContinuityCurrent}=await import(process.argv[1]); const request=JSON.parse(process.argv[2]); const evidence=captureRetainedContinuity(request); assertRetainedContinuityCurrent(request,evidence); console.log(JSON.stringify(evidence));"
epoch = "const {renameSync,writeFileSync,readFileSync}=await import('node:fs'); const {captureRetainedContinuity,assertRetainedContinuityCurrent}=await import(process.argv[1]); const request=JSON.parse(process.argv[2]); const evidence=captureRetainedContinuity(request); const path=request.continuity.historyFiles[0].path; const bytes=readFileSync(path); renameSync(path,path+'.previous'); writeFileSync(path,bytes,{mode:0o600}); try {assertRetainedContinuityCurrent(request,evidence);process.exit(1);} catch(e) {if(!e.message.includes('continuity_changed'))throw e;}"
wal = "const {writeFileSync,unlinkSync}=await import('node:fs'); const {captureRetainedContinuity,assertRetainedContinuityCurrent}=await import(process.argv[1]); const request=JSON.parse(process.argv[2]); const evidence=captureRetainedContinuity(request); const path=request.continuity.historyFiles[0].path+'-wal'; writeFileSync(path,'committed record',{mode:0o600}); try {assertRetainedContinuityCurrent(request,evidence);process.exit(1);} catch(e) {if(!e.message.includes('history_wal_unqualified'))throw e;} finally {unlinkSync(path);}"
refusal = "const {captureRetainedContinuity}=await import(process.argv[1]); try {captureRetainedContinuity(JSON.parse(process.argv[2])); process.exit(1);} catch(e) {if(!e.message.includes('retained_target_unproven')) throw e;}"
def run(code, value):
    return subprocess.run([sys.argv[1],'--input-type=module','-e',code,sys.argv[2],json.dumps(value)],capture_output=True,text=True,timeout=8)
try:
    result = run(success,request)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout)['targets'][0]['id'] == 'original-target'
    assert 'https://' not in result.stdout and 'UNKNOWN' not in result.stdout
    wrong = json.loads(json.dumps(request))
    wrong['retained'][0]['startToken'] += '0'
    assert run(refusal,wrong).returncode == 0
    assert seen == ['/json/list']
    assert run(epoch,request).returncode == 0
    assert run(wal,request).returncode == 0
    mode[0] = 'changed'
    assert run(refusal,request).returncode == 0
    mode[0] = 'redirect'
    assert run(refusal,request).returncode == 0
    assert seen == ['/json/list'] * 5, seen
finally:
    server.shutdown()
    server.server_close()
    thread.join(timeout=2)
`;
    const result = spawnSync('/usr/bin/python3', ['-I', '-S', '-c', script, process.execPath,
      new URL('./lib/development-runtime-continuity.js', import.meta.url).href, root],
    { encoding: 'utf8', timeout: 30000 });
    assert.equal(result.status, 0, result.stderr);
  });
  scenario('host-precondition', ({ execute, effects, calls, descriptor }) => {
    effects.assertOriginal = () => { throw new Error('changed-host'); };
    assert.throws(execute, /changed-host/);
    assert(!calls.includes('retireOriginal'));
    assert(!existsSync(developmentDrainPath(descriptor)));
  });
  for (const phase of ['stopClients', 'retireOriginal', 'assertRetired', 'assertRetained', 'publish']) {
    scenario(`failure-${phase}`, ({ execute, effects, calls, descriptor, inspect }) => {
      effects[phase] = () => { throw new Error('injected-uncertainty'); };
      assert.throws(execute, /injected-uncertainty/);
      assert.equal(inspect().state, 'RECOVERY_REQUIRED');
      assert(existsSync(developmentDrainPath(descriptor)));
      assert(!calls.includes('publish'));
      const count = calls.length;
      assert.throws(execute, /drain_held/);
      assert.equal(calls.length, count, 'original effects must not replay');
    });
  }
  scenario('candidate-refused-before-retirement', ({ execute, effects, calls, descriptor }) => {
    effects.validateCandidate = () => { throw new Error('candidate-changed'); };
    assert.throws(execute, /candidate-changed/);
    assert(!calls.includes('publish'));
    assert(!existsSync(developmentDrainPath(descriptor)));
    assert(!calls.includes('retireOriginal'));
  });
  for (const [name, invalidPort] of [['duplicate-lane-port', null], ['privileged-lane-port', 1023]]) {
    scenario(name, ({ execute, effects, calls, descriptor, request, selectedEnv }) => {
      const pin = effects.pinStartPlan;
      effects.pinStartPlan = () => {
        const plan = pin();
        plan.lanes.push({ session: 'other', streamPort: invalidPort ?? descriptor.laneStreamPort });
        return plan;
      };
      assert.throws(execute, /successor_stream_ports_invalid/);
      assert.throws(() => probePassiveStreamPorts(
        [descriptor.laneStreamPort, invalidPort ?? descriptor.laneStreamPort], selectedEnv),
      /successor_stream_ports_invalid/);
      assert(!calls.includes('validateCandidate'));
      assert(!calls.includes('stopClients'));
      assert(!calls.includes('retireOriginal'));
      assert(!calls.includes('publish'));
      assert(!calls.includes('startHost'));
      assert(!existsSync(developmentDrainPath(descriptor)));
      assert(!existsSync(join(descriptor.stateDir, 'runtime-adoption', 'dev-transitions', request.transactionId)));
    });
  }
  scenario('drain-tamper', ({ execute, effects, descriptor, calls, inspect }) => {
    effects.retireOriginal = () => writeFileSync(developmentDrainPath(descriptor), '{}');
    assert.throws(execute, /drain_changed/);
    assert(!calls.includes('publish'));
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
  });
  scenario('publication-mismatch', ({ execute, effects, descriptor, inspect }) => {
    effects.publish = () => ({ generation: { generationId: 'wrong', sha256: 'd'.repeat(64) } });
    assert.throws(execute, /publication_mismatch/);
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
  });
  scenario('no-reclaim-of-other-lock', ({ execute, descriptor, calls }) => {
    const path = join(descriptor.stateDir, 'convergence', 'workstation.lock');
    mkdirSync(join(descriptor.stateDir, 'convergence'), { recursive: true });
    writeFileSync(path, 'other-owner\n', { mode: 0o600 });
    assert.throws(execute, /EEXIST/);
    assert.equal(readFileSync(path, 'utf8'), 'other-owner\n');
    assert.deepEqual(calls, []);
  });
  scenario('caller-json-is-not-guard', ({ descriptor, selectedEnv }) => {
    assert.throws(() => installDevelopmentRuntime({ binary, env: selectedEnv,
      publicationGuard: { stateDir: descriptor.stateDir } }), /publication_guard_lost/);
  });
  scenario('unknown-request-field', ({ request }) => {
    assert.throws(() => validateDevelopmentTransitionRequest({ ...request, ready: true }), /request_invalid/);
  });
  scenario('partial-journal-inspection', ({ execute, inspect }) => {
    const result = execute();
    writeFileSync(join(result.journal, 'events.jsonl'), '{"state":"PUBLICATION_INTENT"');
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
    assert.throws(execute, /drain_held/);
  });
  scenario('finish-current-original-only', ({ execute, finish, inspect, descriptor, calls }) => {
    execute();
    const count = calls.length;
    assert.equal(finish().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    assert.deepEqual(calls.slice(count), ['assertPassiveStartupSupported', 'assertStartable', 'assertRetained',
      'reloadUnits', 'assertStartable', 'waitForRetiredStreamPorts', 'assertStartable', 'assertRetained',
      'startHost', 'waitForSuccessor',
      'assertSuccessor', 'assertSuccessorPassive', 'assertRetained', 'publishSuccessorIngress',
      'assertSuccessor', 'assertSuccessorPassive', 'assertRetained', 'assertIngressSelected',
      'assertIngressSelected', 'assertSuccessor', 'assertSuccessorPassive', 'assertRetained']);
    assert(!existsSync(developmentDrainPath(descriptor)));
    assert.equal(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    assert.throws(finish, /original_not_finishable/);
  });
  scenario('stream-occupancy-refuses-before-the-only-start-intent', ({ execute, finish, inspect, effects, calls }) => {
    execute();
    effects.waitForRetiredStreamPorts = () => { throw new Error('successor_stream_port_occupied'); };
    assert.throws(finish, /successor_stream_port_occupied/);
    assert.equal(inspect().state, 'SUCCESSOR_RELOAD_INTENT');
    assert(!calls.includes('startHost'));
  });
  scenario('wait-only-for-selected-time-wait-before-the-start', () => {
    let now = 0;
    const probes = ['time_wait', 'time_wait', 'available'];
    const pauses = [];
    waitForRetiredStreamPorts((timeout) => {
      assert.equal(timeout, 5000);
      return probes.shift();
    }, (ms) => { pauses.push(ms); now += ms; }, () => now);
    assert.deepEqual(pauses, [250, 250]);
    assert.equal(probes.length, 0);
    assert.throws(() => waitForRetiredStreamPorts(() => 'occupied', assert.fail, () => now),
      /successor_stream_port_occupied/);
    assert.throws(() => waitForRetiredStreamPorts(() => 'time_wait', () => { now += 65000; }, () => now),
      /successor_stream_time_wait_expired/);
  });
  scenario('retiring-original-enoent-requires-absence-or-exact-zombie', ({ request }) => {
    const expected = request.host;
    const missingExe = Object.assign(new Error('original exe gone'), { code: 'ENOENT' });
    const gone = () => { throw missingExe; };
    assert.equal(originalHostStillPresent(expected, () => expected, assert.fail), true);
    assert.equal(originalHostStillPresent(expected, gone, () => null), false);
    assert.equal(originalHostStillPresent(expected, gone, () => ({ ...expected, state: 'Z' })), true);
    assert.throws(() => originalHostStillPresent(expected, gone,
      () => ({ ...expected, startToken: expected.startToken + '0', state: 'Z' })), /process_changed/);
    assert.throws(() => originalHostStillPresent(expected, gone, () => ({ ...expected, state: 'S' })),
      /original exe gone/);
    assert.throws(() => originalHostStillPresent(expected, () => ({ ...expected, sha256: 'wrong' }),
      assert.fail), /process_changed/);
    assert.throws(() => originalHostStillPresent(expected, gone, () => { throw new Error('permission denied'); }),
      /permission denied/);
  });
  scenario('retired-host-requires-graceful-exit-and-only-clients-admit-clean-sigterm', () => {
    const normal = { MainPID: '0', ActiveState: 'inactive', Result: 'success',
      ExecMainCode: '1', ExecMainStatus: '0', Type: 'simple', KillSignal: '15', DropInPaths: '' };
    const signaled = { ...normal, ExecMainCode: '2', ExecMainStatus: '15' };
    const unstarted = { ...normal, ExecMainCode: '0' };
    assert(developmentUnitRetirementMatches(normal, false));
    assert(developmentUnitRetirementMatches(normal, true));
    assert(!developmentUnitRetirementMatches(signaled, false));
    assert(developmentUnitRetirementMatches(signaled, true));
    assert(!developmentUnitRetirementMatches(unstarted, false));
    assert(developmentUnitRetirementMatches(unstarted, true));
    for (const changed of [{ Type: 'oneshot' }, { KillSignal: '9' }, { DropInPaths: '/unexpected' },
      { ExecMainCode: '3' }, { ExecMainStatus: '9' }, { Result: 'signal' }, { MainPID: '42' }]) {
      assert(!developmentUnitRetirementMatches({ ...signaled, ...changed }, true));
    }
  });
  scenario('finish-needs-real-successor', ({ execute, finish, inspect, descriptor, effects }) => {
    execute();
    effects.waitForSuccessor = () => { throw new Error('successor-not-ready'); };
    assert.throws(finish, /successor-not-ready/);
    assert.equal(inspect().state, 'SUCCESSOR_START_INTENT');
    assert(existsSync(developmentDrainPath(descriptor)));
  });
  scenario('same-digest-replacement-before-first-readiness', ({ execute, finish, effects, calls, successor }) => {
    execute();
    const replacement = { ...successor, pid: 45, invocationId: 'e'.repeat(32) };
    effects.waitForSuccessor = () => replacement;
    effects.assertSuccessor = () => replacement;
    assert.throws(finish, /successor_changed/);
    assert(!calls.includes('publishSuccessorIngress'));
  });
  scenario('startup-waits-for-the-same-invocations-passive-record', ({ successor }) => {
    let pauses = 0;
    const notPublished = Object.assign(new Error('passive record absent'), { code: 'ENOENT' });
    assert.deepEqual(waitForStartedPassiveSuccessor(successor, () => ({ ...successor }), () => {
      if (pauses === 0) throw notPublished;
      if (pauses === 1) throw new SyntaxError('incomplete record');
    }, () => { pauses++; }), successor);
    assert.equal(pauses, 2);
    let elapsed = 0;
    assert.throws(() => waitForStartedPassiveSuccessor(successor, () => successor,
      () => { throw notPublished; }, () => { elapsed += 10000; }, () => elapsed), /passive record absent/);
    assert.equal(elapsed, 20000);
    assert.throws(() => waitForStartedPassiveSuccessor(successor, () => ({ ...successor, pid: 45 }),
      () => assert.fail('replacement must not reach passive verification'),
      () => assert.fail('replacement must not retry')), /successor_changed/);
  });
  scenario('finish-final-currentness-loss', ({ execute, finish, inspect, descriptor, effects, successor }) => {
    execute();
    let observations = 0;
    effects.assertSuccessor = () => ++observations === 3
      ? { ...successor, pid: successor.pid + 1 } : { ...successor };
    assert.throws(finish, /successor_changed/);
    assert.equal(inspect().state, 'RELEASE_COMMIT_INTENT');
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.throws(finish, /original_not_finishable/);
  });
  scenario('failed-final-check-then-foreign-drain-removal', ({ execute, finish, inspect, descriptor, effects }) => {
    execute();
    const verify = effects.assertIngressSelected;
    let reads = 0;
    effects.assertIngressSelected = (...args) => {
      verify(...args);
      if (++reads === 2) throw new Error('final-fence-lost');
    };
    assert.throws(finish, /final-fence-lost/);
    const drain = developmentDrainPath(descriptor);
    renameSync(drain, `${drain}.foreign`);
    assert.notEqual(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
  });
  scenario('finish-refuses-foreign-drain', ({ execute, finish, descriptor }) => {
    execute();
    const path = developmentDrainPath(descriptor);
    const original = readFileSync(path, 'utf8');
    writeFileSync(path, original.replace('finish-refuses-foreign-drain', 'foreign-operation'));
    assert.throws(finish, /drain_changed/);
    assert(readFileSync(path, 'utf8').includes('foreign-operation'));
  });
  scenario('finish-refuses-recreated-drain', ({ execute, finish, descriptor }) => {
    execute();
    const path = developmentDrainPath(descriptor);
    renameSync(path, `${path}.original`);
    writeFileSync(path, readFileSync(`${path}.original`), { mode: 0o600 });
    assert.throws(finish, /drain_changed/);
    assert(existsSync(path));
  });
  scenario('inspection-without-renderer', ({ execute, request, selectedEnv }) => {
    execute();
    const result = inspectDevelopmentTransition({ transactionId: request.transactionId,
      env: { ...selectedEnv, AGENT_BROWSER_DEV_BROWSER_EXECUTABLE: join(root, 'missing-chrome') } });
    assert.equal(result.state, 'PUBLISHED_DRAIN_HELD');
  });
  scenario('finish-refuses-recovery', ({ execute, finish, effects, descriptor }) => {
    effects.publish = () => { throw new Error('uncertain'); };
    assert.throws(execute, /uncertain/);
    assert.throws(finish, /original_not_finishable/);
    assert(existsSync(developmentDrainPath(descriptor)));
  });
  scenario('ingress-failure-preserves-drain', ({ execute, finish, inspect, effects, descriptor }) => {
    execute();
    effects.publishSuccessorIngress = () => { throw new Error('ingress-uncertain'); };
    assert.throws(finish, /ingress-uncertain/);
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.equal(inspect().state, 'INGRESS_PUBLICATION_INTENT');
    assert.throws(finish, /original_not_finishable/);
  });
  scenario('original-operation-no-second-claim', ({ execute, finish, effects }) => {
    execute(); finish();
    effects.assertOriginal = () => {};
    assert.throws(execute, /EEXIST/);
  });
  scenario('missing-legacy-holder-refuses-before-drain', ({ execute, effects, calls, descriptor }) => {
    effects.withLegacyWriterExclusion = () => { throw new Error('legacy_ingress_holder_unavailable'); };
    assert.throws(execute, /legacy_ingress_holder_unavailable/);
    assert(!existsSync(developmentDrainPath(descriptor)));
    assert(!calls.includes('stopClients'));
  });
  scenario('native-passive-hold-required-before-start', ({ execute, finish, effects, calls, inspect }) => {
    execute();
    effects.assertPassiveStartupSupported = () => { throw new Error('native_passive_start_unavailable'); };
    assert.throws(finish, /native_passive_start_unavailable/);
    assert.equal(inspect().state, 'PUBLISHED_DRAIN_HELD');
    assert(!calls.includes('reloadUnits'));
  });
  scenario('ingress-revision-conflict-refuses-release', ({ execute, finish, effects, descriptor }) => {
    execute();
    const foreign = JSON.parse(readFileSync(descriptor.runtimeHostIngressState, 'utf8'));
    foreign.revision++;
    const start = effects.startHost;
    effects.startHost = () => {
      writeFileSync(descriptor.runtimeHostIngressState, JSON.stringify(foreign));
      return start();
    };
    assert.throws(finish, /ingress_changed/);
    assert.deepEqual(JSON.parse(readFileSync(descriptor.runtimeHostIngressState, 'utf8')), foreign);
    assert(existsSync(developmentDrainPath(descriptor)));
  });
  scenario('ingress-publisher-holds-native-lock', ({ execute, finish, effects, descriptor }) => {
    execute();
    const publish = effects.publishSuccessorIngress;
    effects.publishSuccessorIngress = (...args) => {
      const peer = spawnSync('/usr/bin/python3', ['-I', '-S', '-c',
        'import fcntl, sys; fcntl.flock(open(sys.argv[1], "rb"), fcntl.LOCK_EX | fcntl.LOCK_NB)',
        descriptor.runtimeHostIngressState + '.lock'], { encoding: 'utf8', timeout: 2000 });
      assert.equal(peer.status, 1);
      assert.match(peer.stderr, /BlockingIOError/);
      return publish(...args);
    };
    assert.equal(finish().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
  });
  scenario('finish-readback-after-terminal-event-missing', ({ execute, finish, inspect, descriptor, calls }) => {
    const result = execute();
    assert.equal(finish().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    const events = join(result.journal, 'events.jsonl');
    const beforeTerminal = readFileSync(events, 'utf8').trimEnd().split('\n').slice(0, -1).join('\n') + '\n';
    writeFileSync(events, beforeTerminal);
    assert(!existsSync(developmentDrainPath(descriptor)));
    assert.equal(inspect().events.at(-1).state, 'RELEASE_COMMIT_INTENT');
    assert.equal(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    appendFileSync(events, '{"state":"PUBLISHED_OWNER_ADMISSION_REQU');
    assert.equal(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    assert.throws(finish, /original_not_finishable/);
    assert.equal(calls.filter((call) => call === 'startHost').length, 1);
  });
  scenario('existing-release-receipt-refuses-without-replacement', ({ execute, finish, inspect, descriptor }) => {
    const result = execute();
    const receipt = join(result.journal, 'released-drain.v2.json');
    writeFileSync(receipt, 'foreign receipt', { mode: 0o600 });
    assert.throws(finish);
    assert.equal(readFileSync(receipt, 'utf8'), 'foreign receipt');
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.equal(inspect().state, 'RELEASE_COMMIT_INTENT');
  });
  scenario('passive-sockets-must-be-bound-unlistening-and-owned', ({ descriptor }) => {
    const path = join(descriptor.socketDir, 'runtime-host.sock');
    const ports = { lane: 4951, other: 4952 };
    const evidence = { controlSocketInode: '104', streamSocketInodes: { lane: '105', other: '106' } };
    const owned = new Set(['socket:[104]', 'socket:[105]', 'socket:[106]']);
    const bound = `000: 00000002 00000000 00000000 0001 01 104 ${path}\n`;
    assert(passiveSocketOwnershipMatches(evidence, path, bound, owned, ports));
    assert(!passiveSocketOwnershipMatches(evidence, path, bound.replace('00000000 0001', '00010000 0001'), owned, ports));
    assert(!passiveSocketOwnershipMatches(evidence, path, bound + bound, owned, ports));
    assert(!passiveSocketOwnershipMatches(evidence, path, bound, new Set(['socket:[104]', 'socket:[105]']), ports));
    assert(!passiveSocketOwnershipMatches({ ...evidence, streamSocketInodes: { lane: '104', other: '106' } },
      path, bound, owned, ports));
    assert(!passiveSocketOwnershipMatches(evidence, path, bound, owned, { lane: 4951 }));
  });
  scenario('transition-id-is-host-only', ({ descriptor, request, selectedEnv }) => {
    const ordinary = renderDevelopmentUnits(descriptor, binary, selectedEnv);
    const transition = renderDevelopmentUnits(descriptor, binary, selectedEnv, request.transactionId);
    assert(!ordinary[descriptor.unitNames.runtimeHost].includes('AGENT_BROWSER_DEV_TRANSITION_ID'));
    assert(transition[descriptor.unitNames.runtimeHost].includes(`AGENT_BROWSER_DEV_TRANSITION_ID=${request.transactionId}\n`));
    assert.deepEqual(ordinary[descriptor.unitNames.runtimeHost].match(/^Restart=.*$/gm), ['Restart=on-failure']);
    assert.deepEqual(transition[descriptor.unitNames.runtimeHost].match(/^Restart=.*$/gm), ['Restart=no']);
    assert.equal(ordinary[descriptor.unitNames.backend], transition[descriptor.unitNames.backend]);
    assert.equal(ordinary[descriptor.unitNames.dashboard], transition[descriptor.unitNames.dashboard]);
  });
  scenario('retained-chrome-in-descendant-client-cgroup', () => {
    const group = '/user.slice/user@1000.service/app.slice/agent-browser-dev-dashboard.service';
    assert.throws(() => assertOutsideClientCgroups('0::' + group + '/chrome/renderer\n', [group]),
      /browser_in_client_unit/);
    assert.doesNotThrow(() => assertOutsideClientCgroups('0::' + group + '.other/chrome\n', [group]));
  });
  scenario('owned-profile-descriptor-supports-default-without-peer-or-suffix-matches', () => {
    const profile = join(root, 'owned-user-data');
    for (const directory of ['', 'Default']) {
      for (const database of ['History', 'Cookies', 'Network/Cookies', 'Web Data', 'Login Data']) {
        assert(retainedProfileDatabaseMatches(profile, join(profile, directory, database)));
      }
    }
    for (const descriptor of [join(profile + '-peer', 'Default', 'History'),
      join(profile, 'Other', 'History'), join(profile, 'Default', 'History-journal'),
      join(profile, 'Default', 'History') + ' (deleted)', join(root, 'History')]) {
      assert.equal(retainedProfileDatabaseMatches(profile, descriptor), false);
    }
    assert.equal(retainedProfileDatabaseMatches(profile + '/.', join(profile, 'Default', 'History')), false);
  });
  scenario('candidate-source-replaced-before-publication', ({ selectedEnv }) => {
    const source = join(root, 'mutable-fixture');
    const image = '#!/bin/sh\necho "agent-browser 0.28.0-snapshot"\n';
    writeFileSync(source, image, { mode: 0o700 });
    let observations = 0;
    let statusReads = 0;
    const installed = installDevelopmentRuntime({ binary: source, env: selectedEnv, activate: false,
      observeStatus: () => { statusReads++; return { fixture: true }; },
      snapshotProduction: () => {
        if (++observations === 1) writeFileSync(source, '#!/bin/sh\nexit 99\n');
        return {};
      }, verifyProduction: () => {} });
    assert.equal(readFileSync(installed.generation.binary, 'utf8'), image);
    assert.equal(installed.generation.sha256, createHash('sha256').update(image).digest('hex'));
    assert.match(installed.generation.generationId, /^0\.28\.0-snapshot-/);
    assert.equal(statusReads, 1);
    assert.deepEqual(installed.status, { fixture: true });
    writeFileSync(source, image);
    chmodSync(installed.generation.binary, 0o600);
    assert.throws(() => installDevelopmentRuntime({ binary: source, env: selectedEnv, activate: false,
      observeStatus: () => { throw new Error('unexpected-status-read'); },
      snapshotProduction: () => ({}), verifyProduction: () => {} }), /Immutable development generation/);
  });
  scenario('private-request-reader', ({ request }) => {
    const path = join(root, 'private-input.json');
    writeFileSync(path, JSON.stringify(request), { mode: 0o600 });
    assert.deepEqual(readDevelopmentTransitionRequest(path), request);
    chmodSync(path, 0o644);
    assert.throws(() => readDevelopmentTransitionRequest(path), /request_not_private/);
    chmodSync(path, 0o600);
    const alias = join(root, 'private-input-link.json');
    symlinkSync(path, alias);
    assert.throws(() => readDevelopmentTransitionRequest(alias), /ELOOP/);
    writeFileSync(path, 'not-json-private-value');
    assert.throws(() => readDevelopmentTransitionRequest(path), /^Error: development_transition_request_invalid$/);
  });
  scenario('closed-request-types', ({ request }) => {
    assert.throws(() => validateDevelopmentTransitionRequest({ ...request, transactionId: 42 }), /request_invalid/);
    assert.throws(() => validateDevelopmentTransitionRequest({ ...request,
      retained: [{ ...request.retained[0], profile: '../foreign' }] }), /request_invalid/);
    assert.throws(() => validateDevelopmentTransitionRequest({ ...request, expectedHostSourceCommit: '' }), /request_invalid/);
  });
  console.log(`${cases} distinct provider-free transition cases passed; no real host/Chrome operation.`);
} finally {
  rmSync(root, { recursive: true, force: true });
}
