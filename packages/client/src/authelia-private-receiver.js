import {
  createAutheliaPrivateOwnerWorker, held, isPort, snapshot, snapshotOriginalWire,
} from './authelia-private-owner-worker.js';

const passwordKeys = ['requestId', 'attemptId', 'clientId', 'taskId', 'targetId', 'origin', 'recordId', 'credentialType'];
const factorKeys = [
  'version', 'origin', 'factor_request_ref', 'factor_attempt_ref', 'factor_grant_ref',
  'original_password_request_ref', 'original_password_attempt_ref', 'principal_ref', 'task_ref',
  'target_ref', 'target_generation', 'profile_ref', 'lease_ref', 'account_ref', 'source_ref',
  'issued_at_ms', 'expires_at_ms',
];
const proofFlags = [
  'original_password_input_ack', 'original_password_submit_ack', 'otp_stage_ready', 'capture_safe',
  'peer_input_fenced', 'lease_owned', 'current_principal_task', 'current_target_generation', 'source_effect_admitted',
];
const clockKeys = ['source', 'qualified', 'synchronized', 'timeMs', 'earliestMs', 'latestMs'];
const text = (v) => typeof v === 'string' && v.length > 0 && v.length <= 512 && !/[\x00-\x1f\x7f]/.test(v);
const safe = (v) => Number.isSafeInteger(v) && v >= 0;
const terminalHeld = Object.freeze({terminal: false, authenticated: false, released: false});

function match(value, expected, keys) {
  const copy = snapshot(value, keys);
  if (keys.some((key) => copy[key] !== expected[key])) throw held();
}

export function snapshotAutheliaOriginal(rawOriginal, allowedOrigin) {
  // The trusted host supplies an exact HTTPS origin independently of the attempt.
  if (typeof allowedOrigin !== 'string' || !allowedOrigin.startsWith('https://')
      || URL.parse(allowedOrigin)?.origin !== allowedOrigin) throw held();
  const supplied = snapshot(rawOriginal, ['wire', 'passwordRequest', 'factorBinding']);
  const request = snapshot(supplied.passwordRequest, passwordKeys);
  const binding = snapshot(supplied.factorBinding, factorKeys);
  if (!Object.values(request).every(text) || request.origin !== allowedOrigin
      || request.recordId !== 'authelia-owner' || request.credentialType !== 'password'
      || !factorKeys.slice(0, -2).every((key) => text(binding[key]))
      || binding.version !== 'authelia-private-factor/v2' || binding.origin !== request.origin
      || binding.source_ref !== 'authelia-totp'
      || binding.original_password_request_ref !== request.requestId
      || binding.original_password_attempt_ref !== request.attemptId
      || binding.principal_ref !== request.clientId || binding.task_ref !== request.taskId
      || binding.target_ref !== request.targetId || !safe(binding.issued_at_ms)
      || !safe(binding.expires_at_ms) || binding.expires_at_ms <= binding.issued_at_ms
      || binding.expires_at_ms - binding.issued_at_ms > 120_000) throw held();
  return Object.freeze({wire: snapshotOriginalWire(supplied.wire), passwordRequest: request, factorBinding: binding});
}

export function createAutheliaPrivateReceiver(rawOriginal, rawPorts, allowedOrigin) {
  const {wire, passwordRequest: request, factorBinding: binding} = snapshotAutheliaOriginal(rawOriginal, allowedOrigin);

  const native = snapshot(rawPorts, [
    'isCurrent', 'prepare', 'exchange', 'verifyPrivateReadiness', 'validatePassword',
    'admitFactor', 'assertFactorCurrent', 'readClock', 'readTerminal',
  ]);
  if (!Object.values(native).every(isPort)) throw held();
  const worker = createAutheliaPrivateOwnerWorker(wire, {
    isCurrent: native.isCurrent, prepare: native.prepare, exchange: native.exchange,
  });
  const principal = Object.freeze({id: request.clientId});
  let phase = 'reserved';
  let terminalObservation;

  function originalPassword(actor, proposed) {
    match(actor, principal, ['id']);
    match(proposed, request, passwordKeys);
    worker.current();
  }

  function originalFactor(proposed) {
    match(proposed, binding, factorKeys);
    if (phase !== 'password-acknowledged' && phase !== 'factor-acknowledged') throw held();
    worker.current();
  }

  function qualifiedClock(raw) {
    const clock = snapshot(raw, clockKeys);
    if (clock.source !== 'stable-time' || clock.qualified !== true || clock.synchronized !== true
        || clock.timeMs !== clock.earliestMs || !safe(clock.earliestMs) || !safe(clock.latestMs)
        || clock.earliestMs < binding.issued_at_ms || clock.latestMs < clock.earliestMs
        || clock.latestMs >= binding.expires_at_ms) throw held();
    return clock;
  }

  function checkProof(raw, withClock) {
    const proof = snapshot(raw, ['binding', ...proofFlags, ...(withClock ? ['clock'] : [])]);
    match(proof.binding, binding, factorKeys);
    if (proofFlags.some((key) => proof[key] !== true)) throw held();
    return Object.freeze({...proof, binding, ...(withClock ? {clock: qualifiedClock(proof.clock)} : {})});
  }

  async function checkPassword(port, actor, proposed) {
    originalPassword(actor, proposed);
    try {
      const approved = await port(principal, request);
      worker.current();
      return approved === true;
    } catch {
      throw held();
    }
  }

  async function observeTerminal() {
    try {
      const raw = await native.readTerminal(principal, request);
      worker.current();
      const proof = snapshot(raw, ['terminal', 'authenticated', 'released', 'evidenceId']);
      if (proof.terminal === true && proof.authenticated === true && proof.released === true
          && proof.evidenceId === request.attemptId) {
        return Object.freeze({terminal:true, authenticated:true, released:true,
          evidenceId: request.attemptId});
      }
    } catch {
      // Absent, malformed and uncertain terminal proof stay held.
    }
    return terminalHeld;
  }

  async function readTerminal() {
    try {
      worker.current();
      if (!terminalObservation) {
        // Reserve before entering the port. A lost result can still mean it was dispatched.
        const {promise, resolve} = Promise.withResolvers();
        terminalObservation = promise;
        resolve(observeTerminal());
      }
      const proof = await terminalObservation;
      worker.current();
      return proof;
    } catch {
      return terminalHeld;
    }
  }

  const receiver = Object.freeze({
    async validate(actor, proposed) {
      return checkPassword(native.validatePassword, actor, proposed);
    },
    async use(raw) {
      const use = snapshot(raw, ['principal', 'request', 'credential', 'authorize']);
      originalPassword(use.principal, use.request);
      const credential = snapshot(use.credential, ['username', 'password']);
      if (!text(credential.username) || !credential.username.isWellFormed()
          || typeof credential.password !== 'string' || !credential.password
          || credential.password.length > 4096 || !credential.password.isWellFormed()
          || !isPort(use.authorize) || phase !== 'reserved') throw held();
      try {
        if (!await verifyPrivateReadiness(principal, request) || !await receiver.validate(principal, request)
            || await use.authorize() !== true) throw held();
      } catch {
        throw held();
      }
      if (phase !== 'reserved') throw held();
      phase = 'password-attempted';
      worker.use('PASSWORD_USE', {username: credential.username, password: credential.password});
      phase = 'password-acknowledged';
      return Object.freeze({released: true, authenticated: false});
    },
    async reconcile(raw) {
      const proof = snapshot(raw, ['principal', 'request']);
      originalPassword(proof.principal, proof.request);
      return readTerminal();
    },
  });

  async function verifyPrivateReadiness(actor, proposed) {
    return checkPassword(native.verifyPrivateReadiness, actor, proposed);
  }

  function assertFactorCurrent(proposed) {
    originalFactor(proposed);
    try {
      const proof = checkProof(native.assertFactorCurrent(binding), true);
      worker.current();
      return proof;
    } catch {
      throw held();
    }
  }

  return Object.freeze({
    async resolveReceiver(actor, proposed) {
      originalPassword(actor, proposed);
      return Object.freeze({receiver, verifyPrivateReadiness});
    },
    async admitFactor(proposed) {
      originalFactor(proposed);
      let proof;
      try {
        proof = checkProof(await native.admitFactor(binding), false);
      } catch {
        throw held();
      }
      originalFactor(proposed);
      return proof;
    },
    assertFactorCurrent,
    readClock() {
      worker.current();
      try {
        const result = qualifiedClock(native.readClock(binding));
        worker.current();
        return result;
      } catch {
        throw held();
      }
    },
    async receiveFactor(raw) {
      const factor = snapshot(raw, ['value', 'binding', 'assertFresh']);
      originalFactor(factor.binding);
      const value = snapshot(factor.value, ['username', 'password', 'validFrom', 'validUntil']);
      if (phase !== 'password-acknowledged' || !isPort(factor.assertFresh) || !text(value.username)
          || typeof value.password !== 'string' || value.password.length !== 6 || !/^[0-9]{6}$/.test(value.password)
          || !safe(value.validFrom) || value.validFrom % 30_000 !== 0 || !safe(value.validUntil)
          || value.validUntil - value.validFrom !== 25_000) throw held();
      try {
        if (await factor.assertFresh() !== true) throw held();
      } catch {
        throw held();
      }
      const {clock} = assertFactorCurrent(factor.binding);
      if (phase !== 'password-acknowledged' || clock.earliestMs < value.validFrom
          || clock.latestMs >= value.validUntil) throw held();
      phase = 'factor-attempted';
      worker.use('FACTOR_USE', {code: value.password, validFrom: value.validFrom, validUntil: value.validUntil}, () => {
        const {clock: atExchange} = checkProof(native.assertFactorCurrent(binding), true);
        return atExchange.earliestMs >= value.validFrom && atExchange.latestMs < value.validUntil;
      });
      phase = 'factor-acknowledged';
      return Object.freeze({private_input_ack: true, private_submit_ack: true});
    },
    readTerminal,
  });
}
