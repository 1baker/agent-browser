import assert from 'node:assert/strict';
import fs from 'node:fs';
import childProcess from 'node:child_process';
import net from 'node:net';
import tls from 'node:tls';
import http from 'node:http';
import https from 'node:https';
import http2 from 'node:http2';
import dns from 'node:dns';
import dgram from 'node:dgram';
import { syncBuiltinESMExports } from 'node:module';
import { createHash } from 'node:crypto';

// Harness-only fixture read and output handle, captured before denying subject effects.
const fixtureUrl = new URL('./fixtures/authelia-private-pipe-v1.json', import.meta.url);
const fixture = fs.existsSync(fixtureUrl) ? JSON.parse(fs.readFileSync(fixtureUrl, 'utf8')) : null;
const output = process.stdout.write.bind(process.stdout);
const sourcePath = new URL('../packages/client/src/authelia-private-owner-channel.js', import.meta.url).pathname;
const sourceBytes = fs.readFileSync(sourcePath);
const subjectUrl = 'data:text/javascript;base64,' + sourceBytes.toString('base64');
let effects = 0;
const deny = () => { effects += 1; throw new Error('PUBLIC_TEST_EFFECT_DENIED'); };
for (const mod of [fs, fs.promises, childProcess, net, tls, http, https, http2, dns, dns.promises, dgram]) {
  for (const key of Object.keys(mod)) {
    const prop = Object.getOwnPropertyDescriptor(mod, key);
    if (prop?.writable && typeof prop.value === 'function') mod[key] = deny;
  }
}
for (const key of ['fetch', 'WebSocket']) globalThis[key] = deny;
for (const key of ['binding', 'dlopen', 'kill', 'chdir', 'exit']) process[key] = deny;
process.stdout.write = deny;
process.stderr.write = deny;
for (const key of ['log', 'error', 'warn', 'info', 'debug']) console[key] = deny;
syncBuiltinESMExports();

let count = 0;
function check(name, fn) {
  fn(); count += 1; output(`PASS ${name}\n`);
}
const refuses = (fn) => assert.throws(fn, (error) => error.message === 'PRIVATE_PIPE_FRAME_HELD' && !('cause' in error));

const { serializePrivatePipeFrame, parsePrivatePipeFrame } = await import(subjectUrl);
const header = {
  version: 'authelia-native-private-pipe/v1',
  originalContextDigest: 'a'.repeat(64),
  attachmentBindingDigest: 'b'.repeat(64),
  originalDeadlineRef: 'PUBLIC-original-deadline',
  peerNonce: 'c'.repeat(64),
  direction: 'host-to-native',
  sequence: 1n,
  replyTo: 0n,
  operation: 'VALIDATE',
  payloadLength: 6n,
};
const payload = Buffer.from('PUBLIC');
const frame = serializePrivatePipeFrame(header, payload);
const parsed = parsePrivatePipeFrame(frame, header);
assert.deepEqual({ ...parsed.header }, header);
assert.deepEqual(parsed.payload, payload);
check('public frame round trip', () => {
  assert.deepEqual({ ...parsed.header }, header);
  assert.deepEqual(parsed.payload, payload);
});

if (process.argv.includes('--emit-golden')) {
  output(JSON.stringify({
    schema: 'authelia-private-pipe-public-golden/v1',
    header: Object.fromEntries(Object.entries(header).map(([k, v]) => [k, typeof v === 'bigint' ? v.toString() : v])),
    payloadHex: payload.toString('hex'),
    frameHex: frame.toString('hex'),
    frameSha256: createHash('sha256').update(frame).digest('hex'),
  }) + '\n');
} else {
  check('real serializer matches retained public golden', () => {
    assert.ok(fixture);
    assert.equal(frame.toString('hex'), fixture.frameHex);
    assert.equal(createHash('sha256').update(frame).digest('hex'), fixture.frameSha256);
    assert.deepEqual(parsePrivatePipeFrame(Buffer.from(fixture.frameHex, 'hex'), header).payload, payload);
  });
}
check('copied payload and frame never alias supplied buffers', () => {
  const bytes = Buffer.from('PUBLIC');
  const encoded = serializePrivatePipeFrame(header, bytes);
  bytes.fill(0);
  const decoded = parsePrivatePipeFrame(encoded, header);
  encoded.fill(0);
  assert.equal(decoded.payload.toString(), 'PUBLIC');
  decoded.payload.fill(0);
  assert.deepEqual(parsePrivatePipeFrame(frame, header).payload, payload);
  assert.ok(Object.isFrozen(decoded.header));
});
for (const [key, wrong] of Object.entries({
  originalContextDigest: 'd'.repeat(64), attachmentBindingDigest: 'd'.repeat(64),
  originalDeadlineRef: 'PUBLIC-other-deadline', peerNonce: 'd'.repeat(64),
  direction: 'native-to-host', sequence: 2n, replyTo: 1n, operation: 'FACTOR_USE', payloadLength: 5n,
})) check(`reject trusted expectation mismatch ${key}`, () => refuses(() => parsePrivatePipeFrame(frame, { ...header, [key]: wrong })));
check('unknown operation is refused', () => refuses(() => serializePrivatePipeFrame({ ...header, operation: 'EXEC' }, payload)));
check('legacy socket version is refused', () => refuses(() => serializePrivatePipeFrame({ ...header, version: 'authelia-native-private/v1' }, payload)));
check('payload count must equal actual bytes', () => refuses(() => serializePrivatePipeFrame({ ...header, payloadLength: 1n }, payload)));
check('opening request cannot carry values', () => refuses(() => serializePrivatePipeFrame({ ...header, operation: 'OPEN_ORIGINAL' }, payload)));
check('empty opening request is representable', () => {
  const h = { ...header, operation: 'OPEN_ORIGINAL', payloadLength: 0n };
  assert.equal(parsePrivatePipeFrame(serializePrivatePipeFrame(h, Buffer.alloc(0)), h).payload.length, 0);
});
check('only proper direction for correlated clock subframes', () => {
  for (const operation of ['CLOCK_SAMPLE_REQUEST', 'CLOCK_SAMPLE_RESPONSE']) {
    const direction = operation === 'CLOCK_SAMPLE_REQUEST' ? 'native-to-host' : 'host-to-native';
    const h = { ...header, operation, direction };
    parsePrivatePipeFrame(serializePrivatePipeFrame(h, payload), h);
    refuses(() => serializePrivatePipeFrame({ ...h, direction: direction === 'host-to-native' ? 'native-to-host' : 'host-to-native' }, payload));
  }
});
for (const value of [-1n, 1n << 64n, 1, '1', 1.5, null]) {
  check(`checked u64 rejects ${typeof value}:${value}`, () => {
    for (const key of ['sequence', 'replyTo', 'payloadLength']) refuses(() => serializePrivatePipeFrame({ ...header, [key]: value }, payload));
  });
}
check('u64 maximum and non-ASCII original reference round trip exactly', () => {
  const h = { ...header, sequence: (1n << 64n) - 1n, replyTo: (1n << 64n) - 1n, originalDeadlineRef: 'PUBLIC-期限-𝄞' };
  assert.deepEqual({ ...parsePrivatePipeFrame(serializePrivatePipeFrame(h, payload), h).header }, h);
});
check('text validation refuses control, malformed Unicode and oversized refs', () => {
  for (const originalDeadlineRef of ['', 'PUBLIC\n', 'PUBLIC\u0085', '\ud800', 'x'.repeat(513)]) refuses(() => serializePrivatePipeFrame({ ...header, originalDeadlineRef }, payload));
  for (const originalContextDigest of ['A'.repeat(64), 'a'.repeat(63), 'x'.repeat(64)]) refuses(() => serializePrivatePipeFrame({ ...header, originalContextDigest }, payload));
});
check('body maximum accepted; over maximum refused before use', () => {
  const bytes = Buffer.alloc(65536, 0x50); const h = { ...header, payloadLength: 65536n };
  assert.equal(parsePrivatePipeFrame(serializePrivatePipeFrame(h, bytes), h).payload.length, 65536);
  refuses(() => serializePrivatePipeFrame({ ...h, payloadLength: 65537n }, Buffer.alloc(65537)));
});
check('every truncation is refused', () => {
  for (let i = 0; i < frame.length; i++) refuses(() => parsePrivatePipeFrame(frame.subarray(0, i), header));
});
check('trailing body/header bytes and oversized header cannot be ignored', () => {
  refuses(() => parsePrivatePipeFrame(Buffer.concat([frame, Buffer.from('PUBLIC-extra')]), header));
  const longer = Buffer.concat([frame.subarray(0, frame.length - payload.length), Buffer.from([0]), payload]);
  longer.writeUInt32BE(frame.readUInt32BE(0) + 1, 0);
  refuses(() => parsePrivatePipeFrame(longer, header));
  const huge = Buffer.from(frame); huge.writeUInt32BE(16385, 0);
  refuses(() => parsePrivatePipeFrame(huge, header));
  const fieldHuge = Buffer.from(frame); fieldHuge.writeUInt32BE(0xffffffff, 4);
  refuses(() => parsePrivatePipeFrame(fieldHuge, header));
});
check('fatal UTF8 decoder rejects malformed wire text rather than replacement', () => {
  const bad = Buffer.from(frame); bad[8] = 0xff;
  refuses(() => parsePrivatePipeFrame(bad, header));
});
check('wire text cannot bypass closed version, digests, direction or operation', () => {
  for (const [text, byte] of [
    [header.version, 0x78], [header.originalContextDigest, 0x41],
    [header.originalDeadlineRef, 0x0a], [header.direction, 0x78], [header.operation, 0x78],
  ]) {
    const bad = Buffer.from(frame);
    const offset = bad.indexOf(Buffer.from(text));
    assert.ok(offset >= 8);
    bad[offset] = byte;
    refuses(() => parsePrivatePipeFrame(bad, header));
  }
});
check('every declared operation has exact byte correlation', () => {
  for (const operation of ['OPEN_ORIGINAL', 'VALIDATE', 'PASSWORD_USE', 'FACTOR_ADMIT',
    'FACTOR_CURRENT', 'CLOCK_READ', 'FACTOR_USE', 'TERMINAL_READ', 'RECONCILE_READ']) {
    const bytes = operation === 'OPEN_ORIGINAL' ? Buffer.alloc(0) : payload;
    const h = { ...header, operation, payloadLength: BigInt(bytes.length) };
    assert.equal(parsePrivatePipeFrame(serializePrivatePipeFrame(h, bytes), h).header.operation, operation);
  }
});
check('duplicate, unknown, symbol and missing fields are refused', () => {
  for (const h of [{ ...header, extra: true }, { ...header, [Symbol('extra')]: true }, Object.fromEntries(Object.entries(header).slice(1))]) {
    refuses(() => serializePrivatePipeFrame(h, payload));
    refuses(() => parsePrivatePipeFrame(frame, h));
  }
});
check('outer/expected getters and Proxy hooks never execute', () => {
  let called = 0;
  const getter = { ...header }; Object.defineProperty(getter, 'sequence', { get() { called++; throw new Error('PUBLIC-sensitive'); } });
  const proxy = new Proxy(header, { get() { called++; }, ownKeys() { called++; }, getPrototypeOf() { called++; } });
  const nested = { ...header, originalDeadlineRef: { toString() { called++; return 'PUBLIC'; } } };
  for (const h of [getter, proxy, nested]) { refuses(() => serializePrivatePipeFrame(h, payload)); refuses(() => parsePrivatePipeFrame(frame, h)); }
  assert.equal(called, 0);
});
check('buffer proxies, subclasses and shared backing are refused', () => {
  let called = 0;
  const proxy = new Proxy(payload, { get() { called++; } });
  const subclass = Buffer.from(payload); Object.setPrototypeOf(subclass, Object.create(Buffer.prototype));
  const shared = Buffer.from(new SharedArrayBuffer(6));
  for (const bytes of [proxy, subclass, shared, new Uint8Array(6), null]) {
    refuses(() => serializePrivatePipeFrame(header, bytes));
    refuses(() => parsePrivatePipeFrame(bytes, header));
  }
  assert.equal(called, 0);
});
check('foreign immediate Proxy prototypes are refused without prototype traversal', () => {
  let hooks = 0;
  const trap = new Proxy({}, { getPrototypeOf() { hooks++; throw new Error('PUBLIC-prototype-trap'); } });
  for (const make of [(bytes) => Object.setPrototypeOf(Buffer.from(bytes), trap), () => Object.create(trap)]) {
    refuses(() => serializePrivatePipeFrame(header, make(payload)));
    refuses(() => parsePrivatePipeFrame(make(frame), header));
  }
  assert.equal(hooks, 0);
});
check('shadowed Buffer getters and methods cannot be invoked', () => {
  const bytes = Buffer.from(payload); let called = 0;
  for (const key of ['buffer', 'byteOffset', 'byteLength', 'length', 'copy', 'toString']) {
    Object.defineProperty(bytes, key, { get() { called++; throw new Error('PUBLIC-sensitive'); } });
  }
  assert.deepEqual(parsePrivatePipeFrame(serializePrivatePipeFrame(header, bytes), header).payload, payload);
  assert.equal(called, 0);
});
check('no process/network/private IO or subject logging attempted', () => assert.equal(effects, 0));
output(`PASS ${count} focused public checks; guarded effects ${effects}\n`);
