#!/usr/bin/env node
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, readlinkSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { developmentDeadline } from './lib/development-runtime-deadline.js';
import { beginDevelopmentAdmissionDrain, developmentDrainPath, finishDevelopmentAdmissionDrain,
  withDevelopmentIngressLock, withDevelopmentPublicationLock } from './lib/development-runtime-drain.js';
import { processCensusUnder, developmentRuntimeDescriptor, installDevelopmentRuntime, prepareDevelopmentCandidate, publishDevelopmentRuntimeIngress } from './lib/development-runtime.js';
import { waitForRetiredStreamPorts, waitForStartedPassiveSuccessor } from './lib/development-runtime-transition.js';

const root = mkdtempSync(join(tmpdir(), 'ab-selected-deadline-'));
let cases = 0;
function scenario(name, test) {
  const stateDir = join(root, name);
  mkdirSync(stateDir);
  let now = Date.now();
  const selected = { expiresAt: now + 10000, now: () => now };
  const deadline = developmentDeadline(selected, true);
  const descriptor = { stateDir, runtimeHostIngressState: join(stateDir, 'ingress.json') };
  test({ descriptor, selected, deadline, expire: () => { now += 10001; }, advance: (ms) => { now += ms; } });
  console.log(`PASS: ${name}`);
  cases++;
}
try {
  scenario('remaining-time-never-zero-or-extended', ({ deadline, selected, advance }) => {
    assert.equal(deadline.timeout(500), 500);
    advance(9900);
    assert(deadline.timeout(5000) > 0 && deadline.timeout(5000) <= 100);
    selected.expiresAt += 500000;
    selected.now = () => 0;
    assert.equal(developmentDeadline(selected), deadline);
    advance(100);
    assert.throws(() => deadline.timeout(5000), /selected_deadline_expired/);
    assert.throws(() => deadline.timeout(0), /timeout_invalid/);
  });
  scenario('port-wait-clamps-probe-and-refuses-late-result', ({ deadline, advance }) => {
    advance(9000);
    let observed;
    assert.throws(() => waitForRetiredStreamPorts((timeout) => {
      observed = timeout;
      advance(1001);
      return 'available';
    }, () => assert.fail('no sleep after expiry'), undefined, deadline), /selected_deadline_expired/);
    assert(observed > 0 && observed <= 1000);
  });
  scenario('successor-qualification-expiry-is-not-ready', ({ deadline, expire }) => {
    const identity = { pid: 42 };
    assert.throws(() => waitForStartedPassiveSuccessor(identity, () => identity, expire,
      () => assert.fail('no retry after expiry'), undefined, deadline), /selected_deadline_expired/);
  });
  scenario('direct-drain-release-inherits-lock-deadline', ({ descriptor, deadline, expire }) => {
    withDevelopmentPublicationLock(descriptor, null, (guard) => {
      beginDevelopmentAdmissionDrain(descriptor, guard, 'fixture', 'candidate');
      expire();
      const receipt = join(descriptor.stateDir, 'receipt.json');
      assert.throws(() => finishDevelopmentAdmissionDrain(descriptor, guard, receipt), /selected_deadline_expired/);
      assert(existsSync(developmentDrainPath(descriptor)));
      assert(!existsSync(receipt));
    }, null, deadline);
    assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
  });
  scenario('direct-drain-create-inherits-lock-deadline', ({ descriptor, deadline, expire }) => {
    withDevelopmentPublicationLock(descriptor, null, (guard) => {
      expire();
      assert.throws(() => beginDevelopmentAdmissionDrain(descriptor, guard, 'fixture', 'candidate'), /selected_deadline_expired/);
      assert(!existsSync(developmentDrainPath(descriptor)));
    }, null, deadline);
  });
  scenario('ingress-expiry-during-qualification-preserves-original', ({ descriptor, deadline, expire }) => {
    const previous = JSON.stringify({ schemaVersion: 'agent-browser.runtime-host-ingress.v1', revision: 1,
      bootEpoch: 'linux:fixture', activeTransactionId: null, candidateBackend: null, selectedBackend: {} });
    writeFileSync(descriptor.runtimeHostIngressState, previous);
    withDevelopmentPublicationLock(descriptor, null, (guard) => {
      withDevelopmentIngressLock(descriptor, guard, (ingressGuard) => {
        const successor = { pid: 42, startToken: 'linux:fixture:42', sha256: 'a'.repeat(64),
          executablePath: '/fixture/binary', socketDir: '/fixture/sockets', hostId: 'runtime-host:42',
          get socketIdentity() { expire(); return 'unix:1:2'; } };
        assert.throws(() => publishDevelopmentRuntimeIngress({ descriptor, generationId: 'fixture',
          generationBinary: successor.executablePath, sha256: successor.sha256,
          successor, expectedPrevious: previous, ingressGuard }), /selected_deadline_expired/);
        assert.equal(readFileSync(descriptor.runtimeHostIngressState, 'utf8'), previous);
      });
    }, null, deadline);
  });
  const browser = join(root, 'browser-fixture');
  const candidate = join(root, 'version-fixture');
  writeFileSync(browser, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
  writeFileSync(candidate, '#!/bin/sh\necho "agent-browser 0.28.0-fixture"\n', { mode: 0o700 });
  const fixtureEnv = (name) => ({ PATH: '/usr/bin:/bin', AGENT_BROWSER_DEV_USER_HOME: join(root, name),
    AGENT_BROWSER_DEV_RUNTIME_DIR: join(root, 'run', name), AGENT_BROWSER_DEV_OPERATOR_USER: 'fixture',
    AGENT_BROWSER_DEV_BROWSER_EXECUTABLE: browser, AGENT_BROWSER_DEV_SKIP_SYSTEMD: '1',
    AGENT_BROWSER_DEV_SKILL_SOURCE: join(root, 'missing-skill-source') });
  scenario('selected-publication-explicitly-defers-optional-work', ({ deadline }) => {
    const env = fixtureEnv('publication');
    const result = installDevelopmentRuntime({ binary: candidate, env, activate: false,
      transitionId: 'fixture-publication', deadline,
      observeStatus: () => assert.fail('selected publication probed broad status') });
    assert.equal(result.status, null);
    assert.deepEqual(Object.keys(result.deferred).sort(), ['broadRuntimeStatus', 'skillSynchronization']);
    assert(!existsSync(result.descriptor.presentationProvider.skill.target));
    assert(result.production.unchanged);
  });
  scenario('selected-publication-expiry-retains-partial-selector', ({ deadline, expire }) => {
    const env = fixtureEnv('partial-publication');
    const descriptor = developmentRuntimeDescriptor(env);
    assert.throws(() => installDevelopmentRuntime({ binary: candidate, env, activate: false,
      transitionId: 'fixture-partial', deadline,
      verifyProduction: () => { expire(); },
      observeStatus: () => assert.fail('status after expiry') }), /selected_deadline_expired/);
    assert(existsSync(descriptor.current)); // Ordinary catch would remove this new selector.
    assert(readlinkSync(descriptor.current).includes('0.28.0-fixture-'));
    assert(existsSync(descriptor.executable));
    assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
  });
  scenario('expiry-during-required-snapshot-prevents-publication', ({ deadline, expire }) => {
    const env = fixtureEnv('snapshot-expiry');
    const descriptor = developmentRuntimeDescriptor(env);
    assert.throws(() => installDevelopmentRuntime({ binary: candidate, env, activate: false,
      transitionId: 'fixture-snapshot', deadline,
      snapshotProduction: () => { expire(); return { unknown: true }; } }), /selected_deadline_expired/);
    assert(!existsSync(descriptor.current));
    assert(!existsSync(descriptor.generations));
  });
  scenario('required-unit-child-timeout-never-becomes-unknown-success', () => {
    const bin = join(root, 'fixture-bin');
    mkdirSync(bin);
    writeFileSync(join(bin, 'systemctl'), '#!/usr/bin/python3\nimport time\ntime.sleep(2)\n', { mode: 0o700 });
    const env = { ...fixtureEnv('unit-timeout'), AGENT_BROWSER_DEV_SKIP_SYSTEMD: '0', PATH: bin + ':/usr/bin:/bin' };
    const started = Date.now();
    assert.throws(() => installDevelopmentRuntime({ binary: candidate, env, activate: false,
      transitionId: 'fixture-unit-timeout', deadline: { expiresAt: started + 100 } }),
      /selected_deadline_expired|ETIMEDOUT/);
    assert(Date.now() - started < 1500, 'selected child exceeded its remaining-time bound');
    assert(!existsSync(developmentRuntimeDescriptor(env).current));
  });
  scenario('temporary-version-child-is-bounded', () => {
    const slow = join(root, 'slow-version-fixture');
    writeFileSync(slow, '#!/usr/bin/python3\nimport time\ntime.sleep(2)\nprint("agent-browser 0.28.0-fixture")\n', { mode: 0o700 });
    const started = Date.now();
    assert.throws(() => prepareDevelopmentCandidate(slow, fixtureEnv('slow-version'), null,
      { expiresAt: started + 100 }), /selected_deadline_expired|ETIMEDOUT/);
    assert(Date.now() - started < 1500, 'version child used a fresh five-second timeout');
  });
  for (const code of ['EACCES', 'EIO']) {
    scenario(`known-process-${code}-cannot-become-absence`, ({ deadline }) => {
      const observations = {
        exists: () => true,
        readDirectory: () => ['42'],
        readLink: () => '/fixture/generations/selected/bin/agent-browser',
        getClockTicks: () => 100,
        readFile: (path) => {
          if (path === '/proc/uptime') return '1000 0';
          throw Object.assign(new Error('disposable stat failure'), { code });
        },
        stat: () => ({}),
      };
      assert.throws(() => processCensusUnder('/fixture/generations', deadline, observations),
        /required_process_observation_unqualified/);
      assert.deepEqual(processCensusUnder('/fixture/generations', null, observations), [],
        'ordinary callers retain their prior census behavior');
    });
  }
  for (const disposition of ['confirmed-exit', 'still-present', 'absence-unreadable', 'malformed', 'healthy']) {
    scenario(`known-process-${disposition}`, ({ deadline }) => {
      const observations = {
        exists: () => true, readDirectory: () => ['42'],
        readLink: () => '/fixture/generations/selected/bin/agent-browser', getClockTicks: () => 100,
        readFile: (path) => {
          if (path === '/proc/uptime') return '1000 0';
          if (disposition === 'malformed') return '42 (fixture worker) S malformed';
          if (disposition === 'healthy') return '42 (fixture worker) ' + ['S', ...Array(18).fill('0'), '100'].join(' ');
          throw Object.assign(new Error('stat disappeared'), { code: 'ENOENT' });
        },
        stat: () => {
          if (disposition === 'confirmed-exit') throw Object.assign(new Error('directory absent'), { code: 'ENOENT' });
          if (disposition === 'absence-unreadable') throw Object.assign(new Error('directory unreadable'), { code: 'EACCES' });
          return {};
        },
      };
      if (disposition === 'confirmed-exit') {
        assert.deepEqual(processCensusUnder('/fixture/generations', deadline, observations), []);
      } else if (disposition === 'healthy') {
        assert.deepEqual(processCensusUnder('/fixture/generations', deadline, observations), [{
          pid: 42, startToken: '100', executable: '/fixture/generations/selected/bin/agent-browser', stable: true,
        }]);
      } else assert.throws(() => processCensusUnder('/fixture/generations', deadline, observations),
        /required_process_observation_unqualified/);
    });
  }
  console.log(`${cases} offline deadline boundary cases passed.`);
} finally { rmSync(root, { recursive: true, force: true }); }
