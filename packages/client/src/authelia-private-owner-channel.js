// Pure framing only: private endpoint provenance and action admission belong to the owner.
import { types } from 'node:util';
import { Buffer } from 'node:buffer';

export const PRIVATE_PIPE_VERSION = 'authelia-native-private-pipe/v1';
export const MAX_PRIVATE_PIPE_HEADER_BYTES = 16 * 1024;
export const MAX_PRIVATE_PIPE_BODY_BYTES = 64 * 1024;

const fields = [
  'version', 'originalContextDigest', 'attachmentBindingDigest', 'originalDeadlineRef',
  'peerNonce', 'direction', 'sequence', 'replyTo', 'operation', 'payloadLength',
];
const integers = new Set(['sequence', 'replyTo', 'payloadLength']);
const operations = new Set([
  'OPEN_ORIGINAL', 'VALIDATE', 'PASSWORD_USE', 'FACTOR_ADMIT', 'FACTOR_CURRENT',
  'CLOCK_READ', 'FACTOR_USE', 'TERMINAL_READ', 'RECONCILE_READ',
  'CLOCK_SAMPLE_REQUEST', 'CLOCK_SAMPLE_RESPONSE',
]);
const u64max = (1n << 64n) - 1n;
const typedArray = Object.getPrototypeOf(Uint8Array.prototype);
const getBuffer = Object.getOwnPropertyDescriptor(typedArray, 'buffer').get;
const getOffset = Object.getOwnPropertyDescriptor(typedArray, 'byteOffset').get;
const getLength = Object.getOwnPropertyDescriptor(typedArray, 'byteLength').get;
const getArrayLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
const getResizable = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'resizable').get;
const setBytes = Uint8Array.prototype.set;
const decode = TextDecoder.prototype.decode;
const decoder = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });
const wellFormed = String.prototype.isWellFormed;
const isProxy = types.isProxy;
const descriptors = Object.getOwnPropertyDescriptors;
const getPrototype = Object.getPrototypeOf;
const ownKeys = Reflect.ownKeys;
const alloc = Buffer.alloc;
const from = Buffer.from;
const isBuffer = Buffer.isBuffer;
const read32 = Buffer.prototype.readUInt32BE;
const read64 = Buffer.prototype.readBigUInt64BE;
const write32 = Buffer.prototype.writeUInt32BE;
const write64 = Buffer.prototype.writeBigUInt64BE;

function held() {
  throw new Error('PRIVATE_PIPE_FRAME_HELD');
}

// Check internal slots and bound the copy without invoking caller getters or methods.
function copyBytes(input, max) {
  if (isProxy(input) || getPrototype(input) !== Buffer.prototype || !isBuffer(input)) held();
  const buffer = getBuffer.call(input);
  getArrayLength.call(buffer); // Reject SharedArrayBuffer before copying.
  if (getResizable.call(buffer)) held();
  const length = getLength.call(input);
  if (length > max) held();
  const copy = alloc(length);
  setBytes.call(copy, new Uint8Array(buffer, getOffset.call(input), length));
  return copy;
}

function snapshotHeader(input) {
  if (!input || typeof input !== 'object' || isProxy(input)) held();
  const proto = getPrototype(input);
  if (proto !== Object.prototype && proto !== null) held();
  const props = descriptors(input);
  const keys = ownKeys(props);
  if (keys.length !== fields.length || keys.some((key) => !fields.includes(key))) held();
  const out = Object.create(null);
  for (const key of fields) {
    if (!Object.hasOwn(props[key], 'value')) held();
    out[key] = props[key].value;
    if (integers.has(key)) {
      if (typeof out[key] !== 'bigint' || out[key] < 0n || out[key] > u64max) held();
    } else if (typeof out[key] !== 'string' || !wellFormed.call(out[key])) held();
  }
  if (out.version !== PRIVATE_PIPE_VERSION) held();
  for (const key of ['originalContextDigest', 'attachmentBindingDigest', 'peerNonce']) {
    if (!/^[a-f0-9]{64}$/.test(out[key])) held();
  }
  if (!out.originalDeadlineRef || out.originalDeadlineRef.length > 512 ||
      /[\u0000-\u001f\u007f-\u009f]/u.test(out.originalDeadlineRef)) held();
  if (!['host-to-native', 'native-to-host'].includes(out.direction) || !operations.has(out.operation)) held();
  if (out.operation === 'CLOCK_SAMPLE_REQUEST' && out.direction !== 'native-to-host') held();
  if (out.operation === 'CLOCK_SAMPLE_RESPONSE' && out.direction !== 'host-to-native') held();
  if (out.payloadLength > BigInt(MAX_PRIVATE_PIPE_BODY_BYTES)) held();
  if (out.operation === 'OPEN_ORIGINAL' && out.direction === 'host-to-native' && out.payloadLength !== 0n) held();
  return Object.freeze(out);
}

function encodeHeader(header) {
  const parts = [];
  for (const key of fields) {
    if (integers.has(key)) {
      const bytes = alloc(8);
      write64.call(bytes, header[key]);
      parts.push(bytes);
    } else {
      const bytes = from(header[key], 'utf8');
      const size = alloc(4);
      write32.call(size, bytes.length);
      parts.push(size, bytes);
    }
  }
  const bytes = Buffer.concat(parts);
  if (bytes.length > MAX_PRIVATE_PIPE_HEADER_BYTES) held();
  return bytes;
}

/** Encode exactly one private frame. Neither this function nor its import performs IO. */
export function serializePrivatePipeFrame(input, payload) {
  try {
    const header = snapshotHeader(input);
    const body = copyBytes(payload, MAX_PRIVATE_PIPE_BODY_BYTES);
    if (header.payloadLength !== BigInt(body.length)) held();
    const encoded = encodeHeader(header);
    const size = alloc(4);
    write32.call(size, encoded.length);
    return Buffer.concat([size, encoded, body]);
  } catch {
    held();
  }
}

/** Decode one complete frame against trusted outstanding state, never wire-supplied authority. */
export function parsePrivatePipeFrame(input, expectedInput) {
  try {
    const expected = snapshotHeader(expectedInput);
    const frame = copyBytes(input, 4 + MAX_PRIVATE_PIPE_HEADER_BYTES + MAX_PRIVATE_PIPE_BODY_BYTES);
    if (frame.length < 4) held();
    const end = 4 + read32.call(frame, 0);
    if (end > frame.length || end > 4 + MAX_PRIVATE_PIPE_HEADER_BYTES) held();
    let offset = 4;
    const record = Object.create(null);
    for (const key of fields) {
      const size = integers.has(key) ? 8 : 4;
      if (offset + size > end) held();
      if (integers.has(key)) {
        record[key] = read64.call(frame, offset);
        offset += 8;
      } else {
        const length = read32.call(frame, offset);
        offset += 4;
        if (offset + length > end) held();
        record[key] = decode.call(decoder, new Uint8Array(frame.buffer, frame.byteOffset + offset, length));
        offset += length;
      }
    }
    if (offset !== end) held();
    const header = snapshotHeader(record);
    if (BigInt(frame.length - end) !== header.payloadLength) held();
    for (const key of fields) if (header[key] !== expected[key]) held();
    const payload = alloc(frame.length - end);
    setBytes.call(payload, new Uint8Array(frame.buffer, frame.byteOffset + end, payload.length));
    return Object.freeze({ header, payload });
  } catch {
    held();
  }
}
