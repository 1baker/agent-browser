import { createAutheliaPrivateReceiver, snapshotAutheliaOriginal } from './authelia-private-receiver.js';
import { held, isPort, snapshot } from './authelia-private-owner-worker.js';

const hostKeys = [
  'agent', 'scope', 'passwordJournal', 'factorJournal', 'identityKey', 'run',
  'authorizeAgent', 'assertAgentCurrent', 'sourceEffectAdmission',
];

const factorStatus = Object.freeze({
  status: 'FACTOR_PRIVATE_DELIVERY_ACKNOWLEDGED',
  private_input_ack: true,
  private_submit_ack: true,
  authentication: 'UNVERIFIED',
  phone_entry_changed: false,
});

function passwordStatus(raw) {
  try {
    const value = snapshot(raw, ['status', 'released', 'authenticated']);
    if (value.status === 'AUTHENTICATED' && value.released === true && value.authenticated === true) {
      return Object.freeze({status: 'AUTHENTICATED', released: true, authenticated: true});
    }
  } catch {}
  try {
    const value = snapshot(raw, ['status', 'released']);
    if (value.status === 'RECEIVING_OUTCOME_UNKNOWN' && value.released === true) {
      return Object.freeze({status: 'RECEIVING_OUTCOME_UNKNOWN', released: true});
    }
  } catch {}
  const {status} = snapshot(raw, ['status']);
  if (status === 'RECEIVING_OUTCOME_UNKNOWN' || status === 'NOT_READY_PRIVATE_RECEIVER'
      || status === 'NOT_READY_PRIVATE_CUSTODY') return Object.freeze({status});
  throw held();
}

/** The pinned caller supplies the admitted host factory and its private inputs. */
export function createAutheliaPrivateHostEntry(raw) {
  try {
    const {original: proposed, native, hostOptions, createHost, allowedOrigin} = snapshot(raw, [
      'original', 'native', 'hostOptions', 'createHost', 'allowedOrigin',
    ]);
    if (!isPort(createHost)) throw held();
    const original = snapshotAutheliaOriginal(proposed, allowedOrigin);
    const adapter = createAutheliaPrivateReceiver(original, native, allowedOrigin);
    const options = snapshot(hostOptions, hostKeys);
    const host = snapshot(createHost(Object.freeze({
      ...options,
      resolveReceiver: adapter.resolveReceiver,
      admitFactor: adapter.admitFactor,
      assertFactorCurrent: adapter.assertFactorCurrent,
      readClock: adapter.readClock,
    })), ['password', 'factorDelivery']);
    const password = snapshot(host.password, ['use']);
    const factor = snapshot(host.factorDelivery, ['deliver', 'status']);
    if (!isPort(password.use) || !isPort(factor.deliver) || !isPort(factor.status)) throw held();
    const principal = Object.freeze({id: original.passwordRequest.clientId});

    return Object.freeze({
      async usePassword() {
        try {
          const result = passwordStatus(await password.use(principal, original.passwordRequest));
          if (result.status === 'AUTHENTICATED') {
            const proof = await adapter.readTerminal();
            if (proof.terminal !== true) return Object.freeze({status: 'RECEIVING_OUTCOME_UNKNOWN'});
          }
          return result;
        } catch {
          throw held();
        }
      },
      async deliverFactor() {
        try {
          const keys = Object.keys(factorStatus);
          const status = snapshot(await factor.deliver(original.factorBinding, adapter.receiveFactor), keys);
          if (keys.some((key) => status[key] !== factorStatus[key])) throw held();
          return factorStatus;
        } catch {
          throw held();
        }
      },
      readTerminal: adapter.readTerminal,
    });
  } catch {
    throw held();
  }
}
