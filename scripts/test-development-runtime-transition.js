#!/usr/bin/env node
import assert from 'node:assert/strict';
import { appendFileSync, chmodSync, existsSync, mkdtempSync, mkdirSync, readFileSync,
  renameSync, symlinkSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { developmentRuntimeDescriptor, installDevelopmentRuntime } from './lib/development-runtime.js';
import { finishDevelopmentTransition, inspectDevelopmentTransition, transitionDevelopmentRuntime,
  readDevelopmentTransitionRequest, validateDevelopmentTransitionRequest } from './lib/development-runtime-transition.js';
import { assertDevelopmentPublication, developmentDrainPath } from './lib/development-runtime-drain.js';

const root = mkdtempSync(join(tmpdir(), 'ab-dev-transition-'));
const browser = join(root, 'chrome');
const binary = join(root, 'candidate');
writeFileSync(browser, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
writeFileSync(binary, '#!/bin/sh\necho "agent-browser 0.28.0-fixture"\n', { mode: 0o700 });
const env = { ...process.env, AGENT_BROWSER_DEV_USER_HOME: join(root, 'home'),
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
    const effects = Object.fromEntries(['validateCandidate', 'assertOriginal', 'assertSuccessor', 'publishSuccessorIngress', 'stopClients',
      'retireOriginal', 'assertRetired', 'assertRetained'].map((key) => [key, () => calls.push(key)]));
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
    const execute = () => transitionDevelopmentRuntime({ request, env: selectedEnv, effects });
    const inspect = () => inspectDevelopmentTransition({ transactionId: name, env: selectedEnv });
    const finish = () => finishDevelopmentTransition({ transactionId: name, env: selectedEnv, effects });
    run({ request, descriptor, effects, calls, execute, inspect, finish, selectedEnv });
    cases++;
    console.log(`PASS: ${name}`);
  };

  scenario('ordered-drain-held', ({ execute, calls, descriptor, inspect }) => {
    assert.equal(execute().state, 'PUBLISHED_DRAIN_HELD');
    assert.deepEqual(calls, ['validateCandidate', 'assertOriginal', 'assertOriginal', 'stopClients',
      'assertOriginal', 'retireOriginal', 'assertRetired', 'assertRetained', 'validateCandidate',
      'publish', 'assertRetired', 'assertRetained']);
    assert.equal(inspect().state, 'PUBLISHED_DRAIN_HELD');
    assert(existsSync(developmentDrainPath(descriptor)));
    assert(!existsSync(join(descriptor.stateDir, 'convergence', 'workstation.lock')));
    assert.throws(execute, /drain_held/);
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
  scenario('candidate-drift-before-publication', ({ execute, effects, calls, inspect }) => {
    let observations = 0;
    effects.validateCandidate = () => { if (++observations === 2) throw new Error('candidate-changed'); };
    assert.throws(execute, /candidate-changed/);
    assert(!calls.includes('publish'));
    assert.equal(inspect().state, 'RECOVERY_REQUIRED');
  });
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
    assert.deepEqual(calls.slice(count), ['assertSuccessor', 'assertRetained', 'publishSuccessorIngress',
      'assertSuccessor', 'assertRetained']);
    assert(!existsSync(developmentDrainPath(descriptor)));
    assert.equal(inspect().state, 'PUBLISHED_OWNER_ADMISSION_REQUIRED');
    assert.throws(finish, /original_not_finishable/);
  });
  scenario('finish-needs-real-successor', ({ execute, finish, inspect, descriptor, effects }) => {
    execute();
    effects.assertSuccessor = () => { throw new Error('successor-not-ready'); };
    assert.throws(finish, /successor-not-ready/);
    assert.equal(inspect().state, 'PUBLISHED_DRAIN_HELD');
    assert(existsSync(developmentDrainPath(descriptor)));
  });
  scenario('finish-final-currentness-loss', ({ execute, finish, inspect, descriptor, effects }) => {
    execute();
    let observations = 0;
    effects.assertSuccessor = () => { if (++observations === 2) throw new Error('successor-changed'); };
    assert.throws(finish, /successor-changed/);
    assert.equal(inspect().state, 'RELEASE_INTENT');
    assert(existsSync(developmentDrainPath(descriptor)));
    assert.throws(finish, /original_not_finishable/);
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
    assert.equal(inspect().state, 'RELEASE_INTENT');
    assert.throws(finish, /original_not_finishable/);
  });
  scenario('original-operation-no-second-claim', ({ execute, finish, effects }) => {
    execute(); finish();
    effects.assertOriginal = () => {};
    assert.throws(execute, /EEXIST/);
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
