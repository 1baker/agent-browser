import { types } from 'node:util';
import {
  PRIVATE_PIPE_VERSION, serializePrivatePipeFrame, parsePrivatePipeFrame,
} from './authelia-private-owner-channel.js';

const originalKeys = ['originalContextDigest', 'attachmentBindingDigest', 'originalDeadlineRef', 'peerNonce'];
const headerKeys = [
  'version', ...originalKeys, 'direction', 'sequence', 'replyTo', 'operation', 'payloadLength',
];
const acknowledgments = Object.freeze({
  PASSWORD_USE: '{"released":true,"authenticated":false}',
  FACTOR_USE: '{"private_input_ack":true,"private_submit_ack":true}',
});

export const held = () => new Error('AUTHELIA_PRIVATE_RECEIVER_HELD');
export const isPort = (value) => typeof value === 'function' && !types.isProxy(value);

export function snapshot(value, keys) {
  if (!value || typeof value !== 'object' || types.isProxy(value)) throw held();
  const prototype = Object.getPrototypeOf(value);
  if (prototype !== null && prototype !== Object.prototype) throw held();
  const descriptors = Object.getOwnPropertyDescriptors(value);
  if (Reflect.ownKeys(descriptors).length !== keys.length) throw held();
  const copy = Object.create(null);
  for (const key of keys) {
    const field = Object.hasOwn(descriptors, key) && descriptors[key];
    if (!field || !Object.hasOwn(field, 'value') || !field.enumerable) throw held();
    copy[key] = field.value;
  }
  return Object.freeze(copy);
}

export function snapshotOriginalWire(value) {
  return snapshot(value, originalKeys);
}

/**
 * Pure owner-side worker facade. The admitted carrier owns its descriptors,
 * deadline, transport wait and header reservation. No IO is opened here.
 */
export function createAutheliaPrivateOwnerWorker(rawOriginal, rawPorts) {
  const original = snapshotOriginalWire(rawOriginal);
  const ports = snapshot(rawPorts, ['isCurrent', 'prepare', 'exchange']);
  if (!Object.values(ports).every(isPort)) throw held();

  const probe = serializePrivatePipeFrame({
    version: PRIVATE_PIPE_VERSION, ...original, direction: 'host-to-native',
    sequence: 0n, replyTo: 0n, operation: 'OPEN_ORIGINAL', payloadLength: 0n,
  }, Buffer.alloc(0));
  probe.fill(0);

  let lastRequest = -1n;
  let lastReply = -1n;

  function current() {
    try {
      if (ports.isCurrent(original) === true) return;
    } catch {
      // Keep caller and private port faults off the result surface.
    }
    throw held();
  }

  function use(operation, body, verifyFactorWindow) {
    if (!Object.hasOwn(acknowledgments, operation)
        || (operation === 'FACTOR_USE' && !isPort(verifyFactorWindow))) throw held();
    const expected = acknowledgments[operation];
    const payload = Buffer.from(JSON.stringify(body), 'utf8');
    let frame;
    try {
      current();
      const pair = snapshot(ports.prepare(operation, payload.length, expected.length), ['request', 'reply']);
      const request = snapshot(pair.request, headerKeys);
      const reply = snapshot(pair.reply, headerKeys);
      if (originalKeys.some((key) => request[key] !== original[key] || reply[key] !== original[key])
          || request.version !== PRIVATE_PIPE_VERSION || reply.version !== PRIVATE_PIPE_VERSION
          || request.direction !== 'host-to-native' || reply.direction !== 'native-to-host'
          || request.operation !== operation || reply.operation !== operation
          || typeof request.sequence !== 'bigint' || request.sequence <= lastRequest
          || typeof reply.sequence !== 'bigint' || reply.sequence <= lastReply
          || reply.replyTo !== request.sequence || request.payloadLength !== BigInt(payload.length)
          || reply.payloadLength !== BigInt(expected.length)) throw held();
      serializePrivatePipeFrame(reply, Buffer.from(expected, 'utf8'));
      frame = serializePrivatePipeFrame(request, payload);
      current();
      lastRequest = request.sequence;
      lastReply = reply.sequence;
      if (operation === 'FACTOR_USE' && verifyFactorWindow() !== true) throw held();
      const response = parsePrivatePipeFrame(ports.exchange(frame), reply).payload;
      current();
      if (!response.equals(Buffer.from(expected, 'utf8'))) throw held();
    } catch {
      throw held();
    } finally {
      payload.fill(0);
      frame?.fill(0);
    }
  }

  return Object.freeze({current, use});
}
