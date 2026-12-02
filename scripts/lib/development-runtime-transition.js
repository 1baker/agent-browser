import { developmentDeadlineChildOptions, developmentDeadline, checkDevelopmentDeadline, developmentDeadlineTimeout } from './development-runtime-deadline.js';
import { AsyncLocalStorage } from 'node:async_hooks';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, constants, existsSync, fstatSync, fsyncSync, lstatSync, mkdirSync,
  openSync, readFileSync, readlinkSync, readdirSync, realpathSync, writeFileSync } from 'node:fs';
import { hostname, userInfo } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { fileURLToPath } from 'node:url';
import { assertPassiveCapability } from './development-passive-capability.js';
import { developmentRuntimeDescriptor, developmentRuntimeStateDirectory, installDevelopmentRuntime,
  prepareDevelopmentCandidate, publishDevelopmentRuntimeIngress,
  renderDevelopmentUnits } from './development-runtime.js';
import { assertDevelopmentIngressHeld, assertDevelopmentPublication, beginDevelopmentAdmissionDrain, developmentDrainPath,
  developmentDrainWasReleased,
  finishDevelopmentAdmissionDrain, syncDirectory, withDevelopmentIngressLock,
  withDevelopmentPublicationLock, writeExclusivePrivate } from './development-runtime-drain.js';
import { assertRetainedContinuityCurrent, captureRetainedContinuity, validateRetainedContinuity } from './development-runtime-continuity.js';

// Selected context follows callbacks created during orchestration, including
// deferred/forwarding calls. Direct method use outside a selection retains its
// own bound context; a nested selection cannot replace an active deadline.
const selectedOrchestration = new AsyncLocalStorage();
function inSelectedOrchestration(options, operation) {
  const deadline = developmentDeadline(options.deadline, true);
  const env = Object.freeze({ ...(options.env ?? process.env) });
  assertSelectedMethodContext(deadline, env);
  deadline.check();
  return selectedOrchestration.run(Object.freeze({ deadline, env }),
    () => operation({ ...options, deadline }));
}

function assertSelectedMethodContext(deadline, env) {
  const active = selectedOrchestration.getStore();
  if (!active) return;
  if (active.deadline !== deadline) fail('effect_deadline_context_changed');
  if (!isDeepStrictEqual(active.env, env)) fail('effect_environment_context_changed');
  active.deadline.check();
}

// Factory adapters carry an opaque, immutable context. A caller cannot pass a
// real adapter whose internal children use a later deadline than orchestration.
const realEffectContexts = new WeakMap();
const realEffectMethods = new WeakSet();
function selectedTransitionEffects(env, deadline, supplied) {
  const effects = supplied ?? createDevelopmentTransitionEffects(env, deadline);
  const bound = realEffectContexts.get(effects);
  if (bound) {
    if (bound.deadline !== deadline) fail('effect_deadline_context_changed');
    if (!isDeepStrictEqual(bound.env, { ...env })) fail('effect_environment_context_changed');
    deadline.check();
    bound.qualifyRealm(); // Still before the publication lock, after context validation.
    deadline.check();
  } else if (env.AGENT_BROWSER_DEV_SKIP_SYSTEMD !== '1'
      || Object.values(effects).some((method) => realEffectMethods.has(method))) {
    fail('effect_deadline_context_unbound');
  }
  return effects;
}

const SCHEMA = 'agent-browser.dev-retained-transition.v1';
const ID = /^[a-zA-Z0-9][a-zA-Z0-9._-]{0,95}$/;
const SHA = /^[a-f0-9]{64}$/;
const RELEASE_RECEIPT = 'released-drain.v2.json';
const START_KEYS = ['pid', 'startToken', 'executablePath', 'sha256', 'invocationId'];
const digest = (bytes) => createHash('sha256').update(bytes).digest('hex');
const fail = (code) => { throw new Error(`development_transition_${code}`); };

// pidfd pins the process while checking kernel identity. Unit-name or numeric-PID
// signals alone could hit a replacement between the check and the signal.
const SIGNAL_ORIGINAL = `
import hashlib, os, signal, sys, time
pid, token, sha, unit = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
fd = os.pidfd_open(pid, 0)
try:
    root = '/proc/' + str(pid)
    assert os.stat(root).st_uid == os.getuid(), 'owner changed'
    stat = open(root + '/stat').read()
    ticks = stat[stat.rindex(')') + 2:].split()[19]
    boot = open('/proc/sys/kernel/random/boot_id').read().strip()
    assert 'linux:' + boot + ':' + ticks == token, 'start changed'
    with open(root + '/exe', 'rb') as f:
        assert hashlib.file_digest(f, 'sha256').hexdigest() == sha, 'executable changed'
    assert any(x.endswith('/' + unit) for x in open(root + '/cgroup').read().splitlines()), 'unit changed'
    assert time.time() * 1000 < int(sys.argv[5]), 'selected deadline expired'
    signal.pidfd_send_signal(fd, signal.SIGTERM)
finally:
    os.close(fd)
`;

function keys(value, expected) {
  if (!value || typeof value !== 'object' || Array.isArray(value)
      || Object.keys(value).sort().join() !== [...expected].sort().join()) fail('request_invalid');
}

/** Selectors bind the original operation; they do not grant browser, task or Send rights. */
export function validateDevelopmentTransitionRequest(request) {
  const modeFields = Object.hasOwn(request ?? {}, 'retirementMode') ? ['retirementMode'] : [];
  const continuityFields = request?.retirementMode === 'graceful-exit' ? ['continuity'] : [];
  keys(request, ['schemaVersion', 'transactionId', 'candidateBinary', 'candidateSha256',
    'candidateGenerationId', 'expectedGenerationId', 'expectedHostSourceCommit', 'host', 'retained',
    ...modeFields, ...continuityFields]);
  if (modeFields.length && !['strict', 'graceful-exit'].includes(request.retirementMode)) fail('request_invalid');
  if (['schemaVersion', 'transactionId', 'candidateBinary', 'candidateSha256', 'candidateGenerationId',
    'expectedGenerationId', 'expectedHostSourceCommit'].some((key) => typeof request[key] !== 'string'
      || request[key].includes('\0'))) fail('request_invalid');
  if (request.schemaVersion !== SCHEMA || !ID.test(request.transactionId)
      || !ID.test(request.expectedGenerationId) || !ID.test(request.candidateGenerationId)
      || !/^[a-f0-9]{40}$/.test(request.expectedHostSourceCommit)
      || !SHA.test(request.candidateSha256) || !isAbsolute(request.candidateBinary)
      || !request.candidateGenerationId.endsWith(`-${request.candidateSha256.slice(0, 12)}`)
      || request.candidateGenerationId === request.expectedGenerationId
      || !Array.isArray(request.retained) || request.retained.length !== 1) fail('request_invalid');
  for (const [record, browser] of [[request.host, false], [request.retained[0], true]]) {
    keys(record, ['pid', 'startToken', 'sha256', ...(browser ? ['profile'] : [])]);
    if (!Number.isSafeInteger(record.pid) || record.pid <= 1 || typeof record.sha256 !== 'string'
        || typeof record.startToken !== 'string' || !SHA.test(record.sha256)
        || !/^linux:[0-9a-f-]{36}:\d+$/.test(record.startToken)
        || (browser && (typeof record.profile !== 'string' || record.profile.includes('\0')
          || !isAbsolute(record.profile)))) fail('request_invalid');
  }
  if (continuityFields.length) validateRetainedContinuity(request.continuity, request.retained[0].profile);
  // Clone before effects so a caller cannot mutate the request during a callback.
  return JSON.parse(JSON.stringify(request));
}

function readPrivateBytes(path, limit) {
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid() || (stat.mode & 0o077) !== 0
        || stat.size > limit) fail('request_not_private');
    return readFileSync(fd, 'utf8');
  } finally { closeSync(fd); }
}

export function readDevelopmentTransitionRequest(path) {
  const text = readPrivateBytes(path, 65536);
  let value;
  try { value = JSON.parse(text); } catch { fail('request_invalid'); }
  return validateDevelopmentTransitionRequest(value);
}

function transactionDirectory(stateDir, transactionId) {
  if (typeof transactionId !== 'string' || !ID.test(transactionId)) fail('transaction_id_invalid');
  return join(stateDir, 'runtime-adoption', 'dev-transitions', transactionId);
}

function appendEvent(directory, event) {
  const fd = openSync(join(directory, 'events.jsonl'), constants.O_WRONLY | constants.O_APPEND
    | constants.O_CREAT | constants.O_NOFOLLOW, 0o600);
  try { writeFileSync(fd, `${JSON.stringify({ ...event, recordedAt: new Date().toISOString() })}\n`);
    fsyncSync(fd); } finally { closeSync(fd); syncDirectory(directory); }
}

function readDrainBinding(directory, request) {
  const drain = JSON.parse(readPrivateBytes(join(directory, 'drain-binding.json'), 65536));
  const codec = JSON.parse(drain.bytes);
  if (codec.transactionId !== request.transactionId || codec.candidateGenerationId !== request.candidateGenerationId
      || codec.transactionRevision !== 1 || !Number.isSafeInteger(drain.identity?.dev)
      || !Number.isSafeInteger(drain.identity?.ino)) fail('original_drain_mismatch');
  return drain;
}

/** Offline original readback. A missing terminal event is uncertain, never permission to retry. */
export function inspectDevelopmentTransition({ transactionId, env = process.env }) {
  const stateDir = developmentRuntimeStateDirectory(env);
  const directory = transactionDirectory(stateDir, transactionId);
  const request = readDevelopmentTransitionRequest(join(directory, 'request.json'));
  if (request.transactionId !== transactionId) fail('original_request_mismatch');
  let events;
  let torn;
  try {
    const text = readPrivateBytes(join(directory, 'events.jsonl'), 1048576);
    torn = !text.endsWith('\n');
    const complete = torn ? text.slice(0, text.lastIndexOf('\n') + 1) : text;
    events = complete.trim().split('\n').map((line) => JSON.parse(line));
  } catch { return { state: 'RECOVERY_REQUIRED', transactionId, journal: directory }; }
  let state = torn ? 'RECOVERY_REQUIRED' : events.at(-1)?.state || 'RECOVERY_REQUIRED';
  if (events.at(-1)?.state === 'RELEASE_COMMIT_INTENT') {
    const drain = readDrainBinding(directory, request);
    const receipt = join(directory, RELEASE_RECEIPT);
    if (developmentDrainWasReleased({ stateDir }, drain, receipt)) {
      syncDirectory(dirname(developmentDrainPath({ stateDir })));
      syncDirectory(directory);
      state = developmentDrainWasReleased({ stateDir }, drain, receipt)
        ? 'PUBLISHED_OWNER_ADMISSION_REQUIRED' : 'RECOVERY_REQUIRED';
    } else if (!existsSync(developmentDrainPath({ stateDir }))) state = 'RECOVERY_REQUIRED';
  }
  return { state, transactionId,
    candidateSha256: request.candidateSha256, retirementMode: request.retirementMode ?? 'strict',
    journal: directory, events };
}

// An observation is retained privately, not accepted from the request as authority.
function captureContinuity(request, descriptor, effects, deadline) {
  deadline.check();
  effects.assertRetained(request, descriptor);
  deadline.check();
  const evidence = effects.captureContinuity(request, descriptor);
  deadline.check();
  effects.assertRetained(request, descriptor);
  if (!evidence || typeof evidence !== 'object') fail('continuity_unproven');
  return { transactionId: request.transactionId, retained: request.retained, evidence };
}

function assertContinuity(request, descriptor, directory, effects, deadline) {
  deadline.check();
  if (request.retirementMode !== 'graceful-exit') return;
  const original = JSON.parse(readPrivateBytes(join(directory, 'retained-continuity.json'), 1048576));
  const current = captureContinuity(request, descriptor, effects, deadline);
  // Atomic persistence may replace a ledger with the same bytes. Its original
  // path/content and privacy parent remain bound across shutdown; the current
  // leaf epoch is separately checked during the bounded ingress commit.
  const stable = (record) => {
    if (!Array.isArray(record?.evidence?.histories)) fail('continuity_changed');
    return { ...record, evidence: { ...record.evidence,
      histories: record.evidence.histories.map(({ path, sha256, parent }) => ({ path, sha256, parent })) } };
  };
  if (!isDeepStrictEqual(stable(original), stable(current))) fail('continuity_changed');
  return current.evidence;
}

/** Confirm the native passive record refers to the selected process's bound sockets. */
export function passiveSocketOwnershipMatches(evidence, socketPath, unixTable, ownedFds, streamPorts) {
  const { controlSocketInode: control, streamSocketInodes: streams } = evidence;
  if (!streams || typeof streams !== 'object' || Array.isArray(streams)
      || !isDeepStrictEqual(Object.keys(streams).sort(), Object.keys(streamPorts).sort())) return false;
  const inodes = [control, ...Object.values(streams)];
  if (new Set(inodes).size !== inodes.length || inodes.some((inode) =>
    typeof inode !== 'string' || !/^[1-9]\d*$/.test(inode) || !ownedFds.has(`socket:[${inode}]`))) return false;
  const entries = unixTable.split('\n').map((line) => line.trim().split(/\s+/))
    .filter((fields) => fields[7] === socketPath);
  // Linux flags 00000000 describe a bound, unlistening stream socket.
  return entries.length === 1 && isDeepStrictEqual(entries[0].slice(3, 7), ['00000000', '0001', '01', control]);
}

/** Wait for both kernel readiness and the process-owned passive record. */
export function waitForStartedPassiveSuccessor(start, observe, checkPassive, pause, now = Date.now, selectedDeadline = null) {
  const deadline = now() + 20000;
  for (;;) {
    checkDevelopmentDeadline(selectedDeadline);
    try {
      const successor = observe();
      if (START_KEYS.some((key) => start[key] !== successor[key])) fail('successor_changed');
      checkPassive(successor);
      checkDevelopmentDeadline(selectedDeadline);
      if (now() >= deadline) fail('successor_not_ready');
      return successor;
    } catch (error) {
      const pending = error.message === 'development_transition_successor_not_ready'
        || error.code === 'ENOENT' || error instanceof SyntaxError;
      if (!pending || now() >= deadline) throw error;
    }
    pause(developmentDeadlineTimeout(selectedDeadline, Math.max(1, Math.min(50, deadline - now()))));
  }
}

/** Start the exact successor once and complete the original ingress selection.
 * Native owner/profile-child admission is a later operation.
 */
export function finishDevelopmentTransition(options) {
  return inSelectedOrchestration(options, finishSelectedDevelopmentTransition);
}

function finishSelectedDevelopmentTransition({ transactionId, env = process.env,
  deadline, effects }) {
  deadline = developmentDeadline(deadline, true);
  deadline.check();
  effects = selectedTransitionEffects(env, deadline, effects);
  const descriptor = developmentRuntimeDescriptor(env);
  const directory = transactionDirectory(descriptor.stateDir, transactionId);
  const original = inspectDevelopmentTransition({ transactionId, env });
  if (original.state !== 'PUBLISHED_DRAIN_HELD') fail('original_not_finishable');
  const request = readDevelopmentTransitionRequest(join(directory, 'request.json'));
  const drain = readDrainBinding(directory, request);
  const originalDeadline = JSON.parse(readPrivateBytes(join(directory, 'selected-deadline.json'), 1024));
  if (originalDeadline.expiresAt !== deadline.expiresAt) fail('deadline_context_changed');
  return withDevelopmentPublicationLock(descriptor, null, (guard) => {
    // Re-read under the same lock; an earlier finish intent is never replayed.
    if (inspectDevelopmentTransition({ transactionId, env }).state !== 'PUBLISHED_DRAIN_HELD') {
      fail('original_not_finishable');
    }
    const plan = JSON.parse(readPrivateBytes(join(directory, 'start-plan.json'), 1048576));
    const published = JSON.parse(readPrivateBytes(join(directory, 'published-plan.json'), 1048576));
    const checkpoint = (state, data = {}) => {
      assertDevelopmentPublication(descriptor, guard);
      deadline.check();
      appendEvent(directory, { state, ...data });
    };
    deadline.check();
    effects.assertPassiveStartupSupported(request, descriptor);
    deadline.check();
    effects.assertStartable(request, descriptor, plan, published);
    assertContinuity(request, descriptor, directory, effects, deadline);
    deadline.check();
    effects.assertRetained(request, descriptor);
    checkpoint('SUCCESSOR_RELOAD_INTENT');
    deadline.check();
    effects.reloadUnits(descriptor);
    deadline.check();
    effects.assertStartable(request, descriptor, plan, published, true);
    deadline.check();
    effects.waitForRetiredStreamPorts(plan);
    deadline.check();
    effects.assertStartable(request, descriptor, plan, published, true);
    deadline.check();
    effects.assertRetained(request, descriptor);
    checkpoint('SUCCESSOR_START_INTENT');
    deadline.check();
    const start = effects.startHost(request, descriptor, drain, directory);
    if (!start || !Number.isSafeInteger(start.pid) || start.pid <= 1
        || !/^linux:[0-9a-f-]{36}:\d+$/.test(start.startToken)
        || !/^[0-9a-f]{32}$/.test(start.invocationId) || /^0+$/.test(start.invocationId)
        || start.sha256 !== request.candidateSha256
        || start.executablePath !== join(descriptor.generations, request.candidateGenerationId, 'bin', 'agent-browser')) {
      fail('selected_start_unproven');
    }
    deadline.check();
    const successor = effects.waitForSuccessor(request, descriptor, drain, plan, start);
    if (START_KEYS.some((key) => start[key] !== successor[key])) fail('successor_changed');
    // Observe network metadata before taking the physical ingress mutex.
    const continuity = assertContinuity(request, descriptor, directory, effects, deadline);
    const assertSuccessor = () => {
      deadline.check();
      if (!isDeepStrictEqual(effects.assertSuccessor(request, descriptor), successor)) fail('successor_changed');
      deadline.check();
      effects.assertSuccessorPassive(request, descriptor, successor, drain, plan);
      deadline.check();
      effects.assertRetained(request, descriptor);
      if (continuity) effects.assertContinuityCurrent(request, descriptor, continuity);
    };
    checkpoint('SUCCESSOR_READY', { successor });
    withDevelopmentIngressLock(descriptor, guard, (ingressGuard) => {
      assertSuccessor();
      checkpoint('INGRESS_PUBLICATION_INTENT');
      deadline.check();
      const ingress = effects.publishSuccessorIngress(request, descriptor, successor, plan, ingressGuard);
      assertSuccessor();
      deadline.check();
      effects.assertIngressSelected(request, descriptor, successor, ingress);
      checkpoint('RELEASE_COMMIT_INTENT', { successor, ingressRevision: ingress.revision });
      deadline.check();
      effects.assertIngressSelected(request, descriptor, successor, ingress);
      assertSuccessor();
      assertDevelopmentIngressHeld(descriptor, ingressGuard);
      finishDevelopmentAdmissionDrain(descriptor, guard, join(directory, RELEASE_RECEIPT), deadline);
      appendEvent(directory, { state: 'PUBLISHED_OWNER_ADMISSION_REQUIRED' });
    }, deadline);
    return { state: 'PUBLISHED_OWNER_ADMISSION_REQUIRED', transactionId,
      journal: directory, browserAuthorityQualified: false, clientsStarted: false };
  }, drain, deadline);
}

/** Drain native effects, retire only the original owner, and publish stopped units.
 * Success deliberately retains the drain. Starting/admitting a successor is a separate act.
 */
export function transitionDevelopmentRuntime(options) {
  return inSelectedOrchestration(options, transitionSelectedDevelopmentRuntime);
}

function transitionSelectedDevelopmentRuntime({ request, env = process.env,
  deadline, effects }) {
  deadline = developmentDeadline(deadline, true);
  deadline.check();
  effects = selectedTransitionEffects(env, deadline, effects);
  const selected = validateDevelopmentTransitionRequest(request);
  const descriptor = developmentRuntimeDescriptor(env);
  const directory = transactionDirectory(descriptor.stateDir, selected.transactionId);
  return withDevelopmentPublicationLock(descriptor, null, (guard) => {
    deadline.check();
    effects.assertOriginal(selected, descriptor);
    // Graceful mode explicitly permits already-admitted/background work until
    // exact normal exit. Its lock assertion is never a legacy-writer assertion.
    const withRetirementGuard = selected.retirementMode === 'graceful-exit'
      ? (operation) => operation(() => assertDevelopmentPublication(descriptor, guard))
      : (operation) => effects.withLegacyWriterExclusion(selected, descriptor, operation);
    return withRetirementGuard((assertHeld) => {
      assertHeld();
      deadline.check();
      effects.assertPassiveStartupSupported(selected, descriptor);
      deadline.check();
      const startPlan = effects.pinStartPlan(selected, descriptor);
      validatePassiveStreamPorts(plannedStreamPorts(startPlan));
      deadline.check();
      const candidate = effects.validateCandidate(selected, descriptor);
      deadline.check();
      mkdirSync(dirname(directory), { recursive: true, mode: 0o700 });
      mkdirSync(directory, { mode: 0o700 }); // O_EXCL-like original operation claim: never join by replay.
      writeExclusivePrivate(join(directory, 'request.json'), JSON.stringify(selected));
      writeExclusivePrivate(join(directory, 'selected-deadline.json'), JSON.stringify({ expiresAt: deadline.expiresAt }));
      writeExclusivePrivate(join(directory, 'start-plan.json'), JSON.stringify(startPlan));
      appendEvent(directory, { state: 'CLAIMED' });
      const checkpoint = (state) => {
        assertDevelopmentPublication(descriptor, guard);
        deadline.check();
        appendEvent(directory, { state });
      };
      try {
        const drain = beginDevelopmentAdmissionDrain(descriptor, guard,
          selected.transactionId, selected.candidateGenerationId, deadline);
        writeExclusivePrivate(join(directory, 'drain-binding.json'), JSON.stringify(drain));
        checkpoint('ADMISSION_DRAINING');
        // Revalidate after publishing the guard; observations never create a browser/client.
        deadline.check();
        effects.assertOriginal(selected, descriptor);
        assertHeld();
        checkpoint('CLIENT_STOP_INTENT');
        deadline.check();
        effects.stopClients(descriptor, selected);
        deadline.check();
        effects.assertOriginal(selected, descriptor);
        assertHeld();
        if (selected.retirementMode === 'graceful-exit') {
          writeExclusivePrivate(join(directory, 'retained-continuity.json'),
            JSON.stringify(captureContinuity(selected, descriptor, effects, deadline)));
          checkpoint('RETIREMENT_CONTINUITY_CAPTURED');
        }
        checkpoint('ORIGINAL_RETIRE_INTENT');
        deadline.check();
        effects.retireOriginal(selected, descriptor, assertHeld);
        deadline.check();
        effects.assertRetired(selected, descriptor);
        deadline.check();
        effects.assertRetained(selected, descriptor);
        assertContinuity(selected, descriptor, directory, effects, deadline);
        checkpoint('ORIGINAL_RETIRED');
        checkpoint('PUBLICATION_INTENT');
        deadline.check();
        const published = effects.publish(selected, descriptor, guard, candidate);
        deadline.check();
        effects.assertRetired(selected, descriptor);
        deadline.check();
        effects.assertRetained(selected, descriptor);
        assertContinuity(selected, descriptor, directory, effects, deadline);
        if (published.generation.generationId !== selected.candidateGenerationId
            || published.generation.sha256 !== selected.candidateSha256) fail('publication_mismatch');
        writeExclusivePrivate(join(directory, 'published-plan.json'),
          JSON.stringify(effects.readPublishedPlan(selected, descriptor, startPlan)));
        checkpoint('PUBLISHED_DRAIN_HELD');
        return { state: 'PUBLISHED_DRAIN_HELD', transactionId: selected.transactionId,
          journal: directory, browserAuthorityQualified: false, clientsStarted: false };
      } catch (error) {
        // No reverse operation, restart or claim cleanup. Inspection is the only automatic follow-up.
        appendEvent(directory, { state: 'RECOVERY_REQUIRED', error: String(error.message || error) });
        throw error;
      }
    });
  }, null, deadline);
}

function systemctl(args, env, deadline) {
  return execFileSync('systemctl', ['--user', ...args], { env, encoding: 'utf8', ...developmentDeadlineChildOptions(deadline, 5000) });
}

function unit(name, env, deadline) {
  const fields = ['LoadState', 'ActiveState', 'MainPID', 'KillMode', 'ExecMainCode', 'ExecMainStatus',
    'Result', 'Type', 'KillSignal', 'ExitType', 'ControlGroup', 'ExecStart', 'FragmentPath', 'DropInPaths',
    'NeedDaemonReload', 'Requires', 'Wants', 'InvocationID', 'NRestarts', 'Restart'];
  const text = systemctl(['show', '--all', name, `--property=${fields.join(',')}`], env, deadline);
  const values = Object.fromEntries(text.trim().split('\n').map((line) => {
    const index = line.indexOf('='); return [line.slice(0, index), line.slice(index + 1)];
  }));
  if (fields.some((field) => !Object.hasOwn(values, field))) fail('unit_observation_incomplete');
  return values;
}

function unitHasNoStopHooks(name, env, deadline) {
  // systemctl's text rendering omits empty arrays even with --all.
  const object = '/org/freedesktop/systemd1/unit/' + name.replace(/[^a-zA-Z0-9]/g,
    (character) => '_' + character.charCodeAt(0).toString(16).padStart(2, '0'));
  const output = execFileSync('busctl', ['--user', 'get-property', 'org.freedesktop.systemd1',
    object, 'org.freedesktop.systemd1.Service', 'ExecStop', 'ExecStopPost'],
  { env, encoding: 'utf8', ...developmentDeadlineChildOptions(deadline, 5000) });
  return output.trim() === 'a(sasbttttuii) 0\na(sasbttttuii) 0';
}

function processInstance(pid) {
  const path = `/proc/${pid}`;
  if (lstatSync(path).uid !== process.getuid()) fail('process_owner_mismatch');
  const stat = readFileSync(`${path}/stat`, 'utf8');
  const fields = stat.slice(stat.lastIndexOf(')') + 2).split(/\s+/);
  const boot = readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim();
  return { pid, startToken: `linux:${boot}:${fields[19]}`, state: fields[0] };
}

function processIdentity(pid) {
  const { startToken } = processInstance(pid);
  return { pid, startToken, sha256: digest(readFileSync(`/proc/${pid}/exe`)) };
}

function assertIdentity(expected, observe = processIdentity) {
  const actual = observe(expected.pid);
  if (['pid', 'startToken', 'sha256'].some((key) => actual[key] !== expected[key])) fail('process_changed');
}

function processPathAbsent(pid) {
  try { lstatSync(`/proc/${pid}`); return false; }
  catch (error) { if (error.code === 'ENOENT') return true; throw error; }
}

function rereadRetiringInstance(pid) {
  try { return processInstance(pid); }
  catch (error) {
    if (error.code === 'ENOENT' && processPathAbsent(pid)) return null;
    throw error;
  }
}

/** The retained host must finish its shutdown handler. Simple clients may die
 * by their configured SIGTERM if the service manager records clean success.
 */
export function developmentUnitRetirementMatches(unit, isClient) {
  if (unit.MainPID !== '0' || unit.ActiveState !== 'inactive' || unit.Result !== 'success') return false;
  if (unit.ExecMainCode === '1' && unit.ExecMainStatus === '0') return true; // CLD_EXITED
  if (!isClient) return false;
  if (unit.ExecMainCode === '0' && unit.ExecMainStatus === '0') return true; // never started
  return unit.Type === 'simple' && unit.KillSignal === '15' && unit.DropInPaths === ''
    && unit.ExecMainCode === '2' && unit.ExecMainStatus === '15'; // CLD_KILLED by SIGTERM
}

/** A disappearing executable is expected only for the exact exiting instance. */
export function originalHostStillPresent(expected, observe = processIdentity, reread = rereadRetiringInstance) {
  try { assertIdentity(expected, observe); return true; }
  catch (error) {
    if (error.code !== 'ENOENT') throw error;
    const current = reread(expected.pid);
    if (!current) return false;
    if (current.pid !== expected.pid || current.startToken !== expected.startToken) fail('process_changed');
    if (current.state === 'Z' || current.state === 'X') return true;
    throw error;
  }
}

// Keep all successful binds open until the probe ends. Do not listen or set a
// reuse option. Any ambiguous EADDRINUSE blocks the selected start.
const PROBE_PASSIVE_STREAM_PORTS = `
import errno, socket, sys

ports = [int(port) for port in sys.argv[1:]]
reserved = []
busy = []
try:
    for port in ports:
        endpoint = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            endpoint.bind(('127.0.0.1', port))
        except OSError as error:
            endpoint.close()
            if error.errno != errno.EADDRINUSE:
                raise
            busy.append(port)
        else:
            reserved.append(endpoint)
    if not busy:
        print('available')
    else:
        rows = {port: [] for port in busy}
        for family in ('tcp', 'tcp6'):
            with open('/proc/net/' + family, encoding='ascii') as table:
                next(table)
                for line in table:
                    fields = line.split()
                    address, port = fields[1].split(':')
                    port = int(port, 16)
                    if port in rows:
                        rows[port].append((family, address, fields[3]))
        print('time_wait' if all(matches and all(
            row == ('tcp', '0100007F', '06') for row in matches
        ) for matches in rows.values()) else 'occupied')
finally:
    for endpoint in reserved:
        endpoint.close()
`;

function plannedStreamPorts(plan) {
  return Array.isArray(plan?.lanes) ? plan.lanes.map((lane) => lane?.streamPort) : [];
}

function validatePassiveStreamPorts(ports) {
  if (!Array.isArray(ports) || !ports.length) fail('successor_stream_ports_invalid');
  const seen = new Set();
  for (const port of ports) {
    if (!Number.isInteger(port) || port < 1024 || port > 65535 || seen.has(port)) {
      fail('successor_stream_ports_invalid');
    }
    seen.add(port);
  }
}

export function probePassiveStreamPorts(ports, env, timeout = 5000, deadline = null) {
  validatePassiveStreamPorts(ports);
  return execFileSync('/usr/bin/python3', ['-I', '-S', '-c', PROBE_PASSIVE_STREAM_PORTS,
    ...ports.map(String)], { env, encoding: 'utf8', ...developmentDeadlineChildOptions(deadline, timeout) }).trim();
}

export function waitForRetiredStreamPorts(probe, pause, now = () => performance.now(), selectedDeadline = null) {
  const deadline = now() + 65000;
  for (;;) {
    const remaining = Math.floor(deadline - now());
    if (remaining < 1) fail('successor_stream_time_wait_expired');
    const state = probe(developmentDeadlineTimeout(selectedDeadline, Math.min(5000, remaining)));
    checkDevelopmentDeadline(selectedDeadline);
    if (now() >= deadline) fail('successor_stream_time_wait_expired');
    if (state === 'available') return;
    if (state !== 'time_wait') fail('successor_stream_port_occupied');
    pause(developmentDeadlineTimeout(selectedDeadline, Math.max(1, Math.min(250, deadline - now()))));
  }
}

/** Compare real systemd ControlGroup paths, including child cgroups. */
export function assertOutsideClientCgroups(procCgroups, clientGroups) {
  const paths = procCgroups.trim().split('\n').map((line) => line.split(':').slice(2).join(':'));
  if (!paths.length || paths.some((path) => !path.startsWith('/'))
      || clientGroups.some((group) => !group.startsWith('/') || group === '/' || group.endsWith('/'))) {
    fail('browser_cgroup_unproven');
  }
  if (paths.some((path) => clientGroups.some((group) => path === group || path.startsWith(group + '/')))) {
    fail('browser_in_client_unit');
  }
}

/** Match only known database descriptors in this exact canonical Chrome user-data root. */
export function retainedProfileDatabaseMatches(profile, descriptorPath) {
  if (typeof profile !== 'string' || !isAbsolute(profile) || resolve(profile) !== profile) return false;
  return ['', 'Default'].some((directory) =>
    ['History', 'Cookies', 'Network/Cookies', 'Web Data', 'Login Data'].some((file) =>
      descriptorPath === join(profile, directory, file)));
}

/** Real user-systemd and kernel adapter; no ensure-daemon, SDK, CDP or browser action. */
export function createDevelopmentTransitionEffects(env, deadline) {
  env = Object.freeze({ ...env });
  deadline = developmentDeadline(deadline, true);
  deadline.check();
  if (process.platform !== 'linux') fail('linux_required');
  if (env.AGENT_BROWSER_DEV_SKIP_SYSTEMD === '1') fail('real_systemd_required');
  // Construction is data-only. Qualify the realm on first use, AFTER entry has
  // validated this adapter's context, never while accepting a supplied adapter.
  let qualified = false;
  const qualifyRealm = () => {
    if (qualified) return;
    // Default DEV only; refuse production and arbitrary realm overrides before locking.
    const home = realpathSync(userInfo().homedir);
    const descriptor = developmentRuntimeDescriptor(env);
    const expectedPaths = {
      pseudoHome: join(home, '.local/share/agent-browser-dev/home'),
      stateDir: join(home, '.local/share/agent-browser-dev/home/.agent-browser'),
      installRoot: join(home, '.local/lib/agent-browser-dev'),
      executable: join(home, '.local/bin/agent-browser-dev'),
      systemdDir: join(home, '.config/systemd/user'),
      socketDir: `/run/user/${process.getuid()}/agent-browser-dev`,
    };
    if (!process.getuid() || descriptor.namespace || Object.entries(expectedPaths).some(([key, path]) =>
      descriptor[key] !== path || realpathSync(path) !== path)) fail('default_dev_realm_mismatch');
    qualified = true;
  };
  const namespace = (pid, descriptor, controlGroup, transactionId = null) => {
    const environment = readFileSync(`/proc/${pid}/environ`, 'utf8').split('\0');
    for (const value of [`HOME=${descriptor.pseudoHome}`, `AGENT_BROWSER_SOCKET_DIR=${descriptor.socketDir}`,
      'AGENT_BROWSER_RUNTIME_HOST=1', 'AGENT_BROWSER_RUNTIME_ENVIRONMENT=development',
      ...(transactionId === null ? [] : [`AGENT_BROWSER_DEV_TRANSITION_ID=${transactionId}`])]) {
      if (environment.filter((entry) => entry.split('=')[0] === value.split('=')[0]).join() !== value) {
        fail('host_namespace_mismatch');
      }
    }
    const cgroups = readFileSync(`/proc/${pid}/cgroup`, 'utf8');
    if (!controlGroup || !cgroups.split('\n').some((line) =>
      line.split(':').slice(2).join(':') === controlGroup)) fail('host_cgroup_mismatch');
  };
  const retained = (request, descriptor, clientGroups = []) => {
    const renderer = digest(readFileSync(descriptor.browserExecutable));
    for (const browser of request.retained) {
      assertIdentity(browser);
      if (browser.sha256 !== renderer) fail('renderer_mismatch');
      const cgroups = readFileSync(`/proc/${browser.pid}/cgroup`, 'utf8');
      assertOutsideClientCgroups(cgroups, clientGroups);
      const parent = realpathSync(join(descriptor.stateDir, 'service', 'disposable-profiles'));
      const profile = realpathSync(browser.profile);
      if (dirname(profile) !== parent || lstatSync(profile).uid !== process.getuid()
          || readlinkSync(join(profile, 'SingletonLock')) !== `${hostname()}-${browser.pid}`) {
        fail('profile_lock_mismatch');
      }
      // Read link metadata only; never open a credential, History or Cookie database.
      if (!readdirSync(`/proc/${browser.pid}/fd`).some((fd) => {
        try { return retainedProfileDatabaseMatches(profile, readlinkSync(`/proc/${browser.pid}/fd/${fd}`)); }
        catch { return false; }
      })) fail('profile_process_unproven');
    }
  };
  const original = (request, descriptor) => {
    const current = realpathSync(descriptor.current);
    if (dirname(current) !== realpathSync(descriptor.generations)
        || current !== join(realpathSync(descriptor.generations), request.expectedGenerationId)) {
      fail('generation_changed');
    }
    const manifest = JSON.parse(readFileSync(join(current, 'generation.json'), 'utf8'));
    const currentBinary = join(current, 'bin', 'agent-browser');
    if (manifest.generationId !== request.expectedGenerationId || manifest.environment !== 'development'
        || manifest.sha256 !== request.host.sha256 || manifest.source?.commit !== request.expectedHostSourceCommit
        || manifest.source?.state !== 'clean'
        || digest(readFileSync(currentBinary)) !== request.host.sha256
        || realpathSync(`/proc/${request.host.pid}/exe`) !== realpathSync(currentBinary)) fail('host_source_mismatch');
    const host = unit(descriptor.unitNames.runtimeHost, env, deadline);
    if (host.LoadState !== 'loaded' || host.ActiveState !== 'active'
        || Number(host.MainPID) !== request.host.pid || host.KillMode !== 'process'
        || host.ExitType !== 'main'
        || !unitHasNoStopHooks(descriptor.unitNames.runtimeHost, env, deadline)) fail('host_unit_mismatch');
    assertIdentity(request.host);
    namespace(request.host.pid, descriptor, host.ControlGroup);
    retained(request, descriptor);
  };
  const retired = (request, descriptor) => {
    if (!processPathAbsent(request.host.pid)) fail('original_process_not_absent');
    for (const name of descriptor.units) {
      if (!developmentUnitRetirementMatches(unit(name, env, deadline), clients(descriptor).includes(name))) {
        fail('retirement_not_clean');
      }
    }
  };
  const candidatePath = (request, descriptor) =>
    join(descriptor.generations, request.candidateGenerationId, 'bin', 'agent-browser');
  const clients = (descriptor) => [descriptor.unitNames.dashboard, descriptor.unitNames.backend];
  const assertClientsStopped = (descriptor) => {
    for (const name of clients(descriptor)) {
      const client = unit(name, env, deadline);
      if (client.ActiveState !== 'inactive' || client.MainPID !== '0') fail('client_unit_running');
    }
  };
  const laneFiles = (descriptor) => {
    const directory = dirname(descriptor.laneManifest);
    return readdirSync(directory).filter((name) => name.endsWith('.json')).sort().map((name) => {
      const bytes = readFileSync(join(directory, name), 'utf8');
      return { name, bytes, manifest: JSON.parse(bytes) };
    });
  };
  const laneScope = ({ name, manifest }) => ({
    name, session: manifest.session, streamPort: manifest.streamPort, runtimeProfile: manifest.runtimeProfile,
  });
  const publishedPlan = (request, descriptor, plan) => {
    const binary = candidatePath(request, descriptor);
    const hostUnit = join(descriptor.systemdDir, descriptor.unitNames.runtimeHost);
    if (realpathSync(descriptor.current) !== dirname(dirname(binary))
        || !lstatSync(binary).isFile() || digest(readFileSync(binary)) !== request.candidateSha256
        || !lstatSync(hostUnit).isFile() || digest(readFileSync(hostUnit)) !== plan.hostUnitSha256) {
      fail('published_plan_changed');
    }
    const lanes = laneFiles(descriptor);
    if (!isDeepStrictEqual(lanes.map(laneScope), plan.lanes)
        || lanes.some(({ manifest }) => manifest.schemaVersion !== 'agent-browser.session-supervisor.v1'
          || manifest.executablePath !== binary || manifest.executableSha256 !== request.candidateSha256)) {
      fail('supervised_lane_plan_changed');
    }
    return lanes.map(({ name, bytes }) => ({ name, sha256: digest(bytes) }));
  };
  const assertSuccessor = (request, descriptor) => {
    if (existsSync(`/proc/${request.host.pid}`)) fail('original_process_not_absent');
    if (realpathSync(descriptor.current) !== dirname(dirname(candidatePath(request, descriptor)))) {
      fail('generation_changed');
    }
    assertClientsStopped(descriptor);
    const observed = unit(descriptor.unitNames.runtimeHost, env, deadline);
    if (observed.NRestarts !== '0') fail('successor_restarted');
    if (observed.LoadState !== 'loaded' || observed.ActiveState !== 'active'
        || !(Number(observed.MainPID) > 1) || !/^[0-9a-f]{32}$/.test(observed.InvocationID)) fail('successor_not_ready');
    const identity = processIdentity(Number(observed.MainPID));
    namespace(identity.pid, descriptor, observed.ControlGroup, request.transactionId);
    if (identity.sha256 !== request.candidateSha256
        || identity.startToken.split(':')[1] !== request.host.startToken.split(':')[1]) fail('successor_changed');
    const executablePath = candidatePath(request, descriptor);
    if (realpathSync(`/proc/${identity.pid}/exe`) !== realpathSync(executablePath)) fail('successor_changed');
    const socket = lstatSync(join(descriptor.socketDir, 'runtime-host.sock'), { bigint: true });
    if (!socket.isSocket() || socket.uid !== BigInt(process.getuid())) fail('successor_socket_changed');
    return { ...identity, executablePath, invocationId: observed.InvocationID,
      socketIdentity: `unix:${socket.dev}:${socket.ino}`, hostId: `runtime-host:${identity.pid}`,
      controlGroup: observed.ControlGroup, socketDir: descriptor.socketDir, home: descriptor.pseudoHome };
  };
  const matchesOriginal = (record, request, drain) => record.transactionId === request.transactionId
    && record.candidateGenerationId === request.candidateGenerationId
    && isDeepStrictEqual(record.drainIdentity, drain.identity)
    && record.drainSha256 === digest(drain.bytes);
  const assertSuccessorPassive = (request, descriptor, successor, drain, plan) => {
    const path = join(descriptor.socketDir, `runtime-host.passive-start.${successor.pid}.json`);
    const evidence = JSON.parse(readPrivateBytes(path, 65536));
    const streamPorts = Object.fromEntries(plan.lanes.filter(({ streamPort }) => streamPort != null)
      .map(({ session, streamPort }) => [session, streamPort]));
    if (evidence.schemaVersion !== 'agent-browser.dev-passive-start.v2'
        || !matchesOriginal(evidence, request, drain)
        || evidence.bootEpoch !== successor.startToken.split(':').slice(0, 2).join(':')
        || !isDeepStrictEqual(evidence.streamPorts, streamPorts)
        || [...START_KEYS, 'socketIdentity', 'hostId', 'socketDir'].some((key) =>
          evidence.successor?.[key] !== successor[key])) fail('successor_passive_unproven');
    const socketPath = join(descriptor.socketDir, 'runtime-host.sock');
    const proc = `/proc/${successor.pid}`;
    const ownedFds = new Set(readdirSync(`${proc}/fd`).map((fd) => {
      try { return readlinkSync(`${proc}/fd/${fd}`); }
      catch (error) { if (error.code === 'ENOENT') return null; throw error; }
    }));
    const unixTable = readFileSync(`${proc}/net/unix`, 'utf8');
    if (!passiveSocketOwnershipMatches(evidence, socketPath, unixTable, ownedFds, streamPorts)) {
      fail('successor_passive_sockets_unproven');
    }
  };
  const operations = {
    // Neither gate can be inferred from a caller's request or the original
    // ordinary drain. Bind the actual holders before enabling systemd effects.
    withLegacyWriterExclusion() { fail('legacy_ingress_holder_unavailable'); },
    // Compiled passive-start v2 support is proven from the sealed build records and
    // current operator Source (#157); it grants no owner, rights, writer hold or Send.
    assertPassiveStartupSupported(request) {
      return assertPassiveCapability({ request, operatorRoot: fileURLToPath(new URL('../../', import.meta.url)), deadline });
    },
    assertSuccessorPassive,
    validateCandidate(request) {
      return prepareDevelopmentCandidate(request.candidateBinary, env,
        { generationId: request.candidateGenerationId, sha256: request.candidateSha256 }, deadline);
    },
    assertOriginal: original, assertRetained: retained, assertRetired: retired,
    captureContinuity(request) { return captureRetainedContinuity(request, undefined, deadline); },
    assertContinuityCurrent(request, _, evidence) { assertRetainedContinuityCurrent(request, evidence); },
    pinStartPlan(request, descriptor) {
      const previousIngress = readPrivateBytes(descriptor.runtimeHostIngressState, 1048576);
      const ingress = JSON.parse(previousIngress);
      if (ingress.schemaVersion !== 'agent-browser.runtime-host-ingress.v1'
          || !Number.isSafeInteger(ingress.revision) || ingress.revision < 1
          || ingress.revision === Number.MAX_SAFE_INTEGER || ingress.activeTransactionId !== null
          || ingress.candidateBackend !== null || ingress.bootEpoch !== request.host.startToken.split(':').slice(0, 2).join(':')
          || ingress.selectedBackend?.pid !== request.host.pid
          || ingress.selectedBackend.binarySha256 !== request.host.sha256
          || ingress.selectedBackend.generationId !== request.expectedGenerationId
          || ingress.selectedBackend.socketDir !== descriptor.socketDir
          || ingress.selectedBackend.topology !== 'single_host') fail('original_ingress_mismatch');
      const name = descriptor.laneManifest.split('/').at(-1);
      const lanes = laneFiles(descriptor).map(laneScope).filter((lane) => lane.name !== name);
      lanes.push({ name, session: descriptor.laneSession, streamPort: descriptor.laneStreamPort,
        runtimeProfile: descriptor.laneSession });
      lanes.sort((left, right) => left.name < right.name ? -1 : left.name > right.name ? 1 : 0);
      const units = renderDevelopmentUnits(descriptor, candidatePath(request, descriptor), env, request.transactionId);
      return { previousIngress, lanes, hostUnitSha256: digest(units[descriptor.unitNames.runtimeHost]) };
    },
    readPublishedPlan: publishedPlan,
    assertStartable(request, descriptor, plan, published, reloaded = false) {
      retired(request, descriptor);
      if (!isDeepStrictEqual(publishedPlan(request, descriptor, plan), published)
          || readPrivateBytes(descriptor.runtimeHostIngressState, 1048576) !== plan.previousIngress) {
        fail('start_plan_changed');
      }
      if (systemctl(['list-jobs', '--no-legend', '--plain'], env, deadline).split('\n').some((line) =>
        descriptor.units.includes(line.trim().split(/\s+/)[1]))) fail('conflicting_unit_job');
      if (reloaded) {
        const host = unit(descriptor.unitNames.runtimeHost, env, deadline);
        const binary = candidatePath(request, descriptor);
        const command = host.ExecStart.match(/^\{\s*path=(\S+) ; argv\[\]=([^;]+?) ;/);
        if (host.LoadState !== 'loaded' || host.NeedDaemonReload !== 'no'
            || host.FragmentPath !== join(descriptor.systemdDir, descriptor.unitNames.runtimeHost)
            || host.DropInPaths !== '' || host.Restart !== 'no'
            || command?.[1] !== binary || command[2] !== binary + ' session supervisor run-host'
            || [host.Requires, host.Wants].some((dependencies) =>
              dependencies.split(/\s+/).some((name) => clients(descriptor).includes(name)))) fail('loaded_unit_mismatch');
      }
    },
    waitForRetiredStreamPorts(plan) {
      const ports = plannedStreamPorts(plan);
      waitForRetiredStreamPorts((timeout) => probePassiveStreamPorts(ports, env, timeout, deadline),
        (ms) => execFileSync('sleep', [String(ms / 1000)], { ...developmentDeadlineChildOptions(deadline, 1000) }), undefined, deadline);
    },
    reloadUnits() { systemctl(['daemon-reload'], env, deadline); },
    startHost(request, descriptor, drain, directory) {
      systemctl(['--job-mode=fail', 'start', descriptor.unitNames.runtimeHost], env, deadline);
      const path = join(directory, 'successor-started.json');
      const localDeadline = Date.now() + 20000;
      let claim;
      for (;;) {
        deadline.check();
        try { claim = JSON.parse(readPrivateBytes(path, 65536)); break; }
        catch (error) {
          if ((error.code !== 'ENOENT' && !(error instanceof SyntaxError)) || Date.now() >= localDeadline) throw error;
        }
        execFileSync('sleep', [String(Math.min(50, deadline.timeout(1000), Math.max(1, localDeadline - Date.now())) / 1000)], { ...developmentDeadlineChildOptions(deadline, 1000) });
      }
      if (claim.schemaVersion !== 'agent-browser.dev-selected-start.v1'
          || !matchesOriginal(claim, request, drain)) fail('selected_start_unproven');
      const host = unit(descriptor.unitNames.runtimeHost, env, deadline);
      if (host.NRestarts !== '0' || host.InvocationID !== claim.start?.invocationId
          || Number(host.MainPID) !== claim.start.pid) fail('successor_changed');
      return claim.start;
    },
    assertSuccessor,
    waitForSuccessor(request, descriptor, drain, plan, start) {
      return waitForStartedPassiveSuccessor(start,
        () => assertSuccessor(request, descriptor),
        (successor) => assertSuccessorPassive(request, descriptor, successor, drain, plan),
        (ms) => execFileSync('sleep', [String(ms / 1000)], { ...developmentDeadlineChildOptions(deadline, 1000) }), undefined, deadline);
    },
    publishSuccessorIngress(request, descriptor, successor, plan, ingressGuard) {
      return publishDevelopmentRuntimeIngress({ descriptor, generationId: request.candidateGenerationId,
        generationBinary: candidatePath(request, descriptor), sha256: request.candidateSha256,
        successor, expectedPrevious: plan.previousIngress, ingressGuard, deadline });
    },
    assertIngressSelected(request, descriptor, successor, ingress) {
      const actual = JSON.parse(readPrivateBytes(descriptor.runtimeHostIngressState, 1048576));
      const selected = actual.selectedBackend;
      if (!isDeepStrictEqual(actual, ingress) || selected.pid !== successor.pid
          || selected.socketIdentity !== successor.socketIdentity || selected.hostId !== successor.hostId
          || selected.socketDir !== successor.socketDir || selected.generationId !== request.candidateGenerationId
          || selected.binarySha256 !== successor.sha256) fail('ingress_selection_changed');
    },
    stopClients(descriptor, request) {
      const groups = clients(descriptor).flatMap((name) => {
        const client = unit(name, env, deadline);
        if (client.ControlGroup) return [client.ControlGroup];
        if (client.ActiveState !== 'inactive' || client.MainPID !== '0') fail('client_cgroup_unproven');
        return [];
      });
      retained(request, descriptor, groups);
      systemctl(['stop', descriptor.unitNames.dashboard, descriptor.unitNames.backend], env, deadline);
    },
    retireOriginal(request, descriptor, assertHeld) {
      original(request, descriptor);
      assertHeld();
      // Real kernel handle, no numeric-PID signal, unit-name race, stop-job timer or fallback.
      execFileSync('/usr/bin/python3', ['-I', '-S', '-c', SIGNAL_ORIGINAL,
        String(request.host.pid), request.host.startToken, request.host.sha256,
        descriptor.unitNames.runtimeHost, String(deadline.childExpiry())], { env, ...developmentDeadlineChildOptions(deadline, 5000), stdio: ['ignore', 'pipe', 'pipe'] });
      const localDeadline = Date.now() + 20000;
      while (Date.now() < localDeadline && originalHostStillPresent(request.host)) {
        assertHeld();
        execFileSync('sleep', [String(Math.min(50, deadline.timeout(1000), Math.max(1, localDeadline - Date.now())) / 1000)], { ...developmentDeadlineChildOptions(deadline, 1000) });
      }
      retired(request, descriptor);
    },
    publish(request, descriptor, publicationGuard, preparedCandidate) {
      retired(request, descriptor);
      return installDevelopmentRuntime({ binary: request.candidateBinary, activate: false, env, publicationGuard, preparedCandidate,
        deadline, transitionId: request.transactionId, expectedCandidate: { generationId: request.candidateGenerationId, sha256: request.candidateSha256 } });
    },
  };
  const effects = Object.freeze(Object.fromEntries(Object.entries(operations).map(([name, operation]) =>
    [name, (...args) => {
      assertSelectedMethodContext(deadline, env);
      deadline.check();
      qualifyRealm();
      deadline.check();
      return operation(...args);
    }])));
  realEffectContexts.set(effects, { deadline, env, qualifyRealm });
  for (const method of Object.values(effects)) realEffectMethods.add(method);
  return effects;
}
