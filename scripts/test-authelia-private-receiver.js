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
function privateModule(file, imports) {
  let text = fs.readFileSync(new URL(`../packages/client/src/${file}`, import.meta.url), 'utf8');
  for (const [name, url] of Object.entries(imports)) text = text.replace(`'./${name}'`, `'${url}'`);
  return 'data:text/javascript;base64,' + Buffer.from(text).toString('base64');
}
const workerUrl = privateModule('authelia-private-owner-worker.js', {'authelia-private-owner-channel.js': subjectUrl});
const receiverUrl = privateModule('authelia-private-receiver.js', {'authelia-private-owner-worker.js': workerUrl});
const entryUrl = privateModule('authelia-private-host-entry.js', {
  'authelia-private-owner-worker.js': workerUrl, 'authelia-private-receiver.js': receiverUrl,
});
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
const { createAutheliaPrivateReceiver } = await import(receiverUrl);
const allowedOrigin = 'https://example.org';
const original = {
  wire: {
    originalContextDigest: header.originalContextDigest,
    attachmentBindingDigest: header.attachmentBindingDigest,
    originalDeadlineRef: header.originalDeadlineRef,
    peerNonce: header.peerNonce,
  },
  passwordRequest: {
    requestId: 'public-password-request', attemptId: 'public-password-attempt',
    clientId: 'public-client', taskId: 'public-task', targetId: 'public-target',
    origin: allowedOrigin, recordId: 'authelia-owner', credentialType: 'password',
  },
  factorBinding: {
    version: 'authelia-private-factor/v2', origin: allowedOrigin,
    factor_request_ref: 'public-factor-request', factor_attempt_ref: 'public-factor-attempt',
    factor_grant_ref: 'public-factor-grant', original_password_request_ref: 'public-password-request',
    original_password_attempt_ref: 'public-password-attempt', principal_ref: 'public-client',
    task_ref: 'public-task', target_ref: 'public-target', target_generation: 'public-generation',
    profile_ref: 'public-profile', lease_ref: 'public-lease', account_ref: 'public-account',
    source_ref: 'authelia-totp', issued_at_ms: 30_000, expires_at_ms: 55_000,
  },
};
const principal = {id: 'public-client'};
const credential = {username: 'PUBLIC', password: 'TEST_ONLY'};
const factorValue = {username: 'PUBLIC', password: '012345', validFrom: 30_000, validUntil: 55_000};
const fixtureClock = {source:'stable-time', qualified:true, synchronized:true, timeMs:31_000, earliestMs:31_000, latestMs:31_001};
const factorFlags = {
  original_password_input_ack: true, original_password_submit_ack: true, otp_stage_ready: true,
  capture_safe: true, peer_input_fenced: true, lease_owned: true,
  current_principal_task: true, current_target_generation: true, source_effect_admitted: true,
};

function receiverFixture(overrides = {}, {onPrepare, changeAck, attempt = original} = {}) {
  let sequence = 0n;
  let pending;
  const operations = [];
  const native = {
    isCurrent: () => true,
    verifyPrivateReadiness: async () => true,
    validatePassword: async () => true,
    prepare(operation, requestLength, replyLength) {
      onPrepare?.(operation);
      const request = {...header, ...attempt.wire, operation, sequence: ++sequence, replyTo: sequence - 1n,
        payloadLength: BigInt(requestLength)};
      const reply = {...request, direction:'native-to-host', sequence: ++sequence,
        replyTo: request.sequence, payloadLength: BigInt(replyLength)};
      pending = {request, reply};
      return pending;
    },
    exchange(wire) {
      const request = parsePrivatePipeFrame(wire, pending.request);
      operations.push({op: request.header.operation, body: JSON.parse(request.payload.toString())});
      const ack = request.header.operation === 'PASSWORD_USE'
        ? '{"released":true,"authenticated":false}'
        : '{"private_input_ack":true,"private_submit_ack":true}';
      return serializePrivatePipeFrame(pending.reply, Buffer.from(changeAck ? changeAck(ack) : ack));
    },
    admitFactor: async (binding) => ({binding, ...factorFlags}),
    assertFactorCurrent: (binding) => ({binding, ...factorFlags, clock: fixtureClock}),
    readClock: () => fixtureClock,
    readTerminal: async () => ({terminal:false, authenticated:false, released:false}),
    ...overrides,
  };
  return {adapter: createAutheliaPrivateReceiver(attempt, native, allowedOrigin), operations, native};
}

check('receiver constructor refuses absent and mismatched configured origins', () => {
  const {native} = receiverFixture();
  assert.throws(() => createAutheliaPrivateReceiver(original, native));
  assert.throws(() => createAutheliaPrivateReceiver(original, native, 'https://example.internal'));
});

{
  const {adapter, operations} = receiverFixture();
  const request = original.passwordRequest;
  const binding = original.factorBinding;
  const pair = await adapter.resolveReceiver(principal, request);
  const stage = {principal, request, credential, authorize: async () => true};
  const factor = {value: factorValue, binding, assertFresh: async () => true};
  await assert.rejects(adapter.receiveFactor(factor));
  assert.equal(await pair.verifyPrivateReadiness(principal, request), true);
  assert.equal(await pair.receiver.validate(principal, request), true);
  assert.deepEqual(await pair.receiver.use(stage), {released:true, authenticated:false});
  await assert.rejects(pair.receiver.use(stage));
  assert.deepEqual(await adapter.receiveFactor(factor), {private_input_ack:true, private_submit_ack:true});
  assert.deepEqual(await pair.receiver.reconcile({principal, request}), {terminal:false, authenticated:false, released:false});
  check('staged private receiver hands only the two bound use bodies to the actual codec', () => {
    assert.deepEqual(operations, [
      {op:'PASSWORD_USE', body:{username:'PUBLIC', password:'TEST_ONLY'}},
      {op:'FACTOR_USE', body:{code:'012345', validFrom:30_000, validUntil:55_000}},
    ]);
  });
}

const refusesUse = (promise) => assert.rejects(promise, (error) =>
  error.message === 'AUTHELIA_PRIVATE_RECEIVER_HELD' && !('cause' in error));
{
  let sends = 0;
  const {adapter} = receiverFixture({exchange() { sends++; throw new Error('PUBLIC-port-error'); }});
  const request = original.passwordRequest;
  await refusesUse(adapter.resolveReceiver(principal, {...request, attemptId:'another-attempt'}));
  const {receiver} = await adapter.resolveReceiver(principal, request);
  const stage = {principal, request, credential, authorize: async () => true};
  await refusesUse(receiver.use(stage));
  await refusesUse(receiver.use(stage));
  check('a lost acknowledgment consumes the attempt and redacts the port failure', () => assert.equal(sends, 1));
}
const hostOptions = {
  agent: {}, scope: {}, passwordJournal: {}, factorJournal: {}, identityKey: Buffer.alloc(32),
  run() { throw new Error('PUBLIC unexpected provider'); }, authorizeAgent() {},
  assertAgentCurrent() {}, sourceEffectAdmission() {},
};
{
  let stale = false;
  const {adapter, operations} = receiverFixture({assertFactorCurrent(binding) {
    return {binding, ...factorFlags, clock: stale
      ? {...fixtureClock, timeMs: 55_000, earliestMs: 55_000, latestMs: 55_001} : fixtureClock};
  }});
  const request = original.passwordRequest;
  const {receiver} = await adapter.resolveReceiver(principal, request);
  await receiver.use({principal, request, credential, authorize: async () => true});
  const factor = {value: factorValue, binding: original.factorBinding, assertFresh: async () => true};
  await refusesUse(adapter.receiveFactor({...factor, value:{...factorValue, password:'012345\n'}}));
  stale = true;
  await refusesUse(adapter.receiveFactor(factor));
  check('malformed code and lost qualified time refuse before factor dispatch', () => assert.equal(operations.length, 1));
}
{
  const {createAutheliaPrivateHostEntry} = await import(entryUrl);
  const {native, operations} = receiverFixture();
  let delegated = 0;
  const entry = createAutheliaPrivateHostEntry({original, native, hostOptions, allowedOrigin, createHost(options) {
    delegated++;
    return {
      password: {async use(actor, request) {
        const {receiver, verifyPrivateReadiness} = await options.resolveReceiver(actor, request);
        assert.equal(await verifyPrivateReadiness(actor, request), true);
        assert.equal(await receiver.validate(actor, request), true);
        const ack = await receiver.use({principal:actor, request, credential, authorize:async () => true});
        assert.deepEqual(ack, {released:true, authenticated:false});
        return {status:'RECEIVING_OUTCOME_UNKNOWN', released:true};
      }},
      factorDelivery: {async deliver(binding, receive) {
        await options.admitFactor(binding);
        assert.equal(options.assertFactorCurrent(binding).clock.latestMs, fixtureClock.latestMs);
        assert.equal(options.readClock().timeMs, fixtureClock.timeMs);
        await receive({binding, value:factorValue, assertFresh: async () => true});
        await options.admitFactor(binding);
        return {status:'FACTOR_PRIVATE_DELIVERY_ACKNOWLEDGED', private_input_ack:true,
          private_submit_ack:true, authentication:'UNVERIFIED', phone_entry_changed:false};
      }, status() {}},
    };
  }});
  assert.equal(delegated, 1);
  assert.equal(operations.length, 0);
  assert.deepEqual(await entry.usePassword(), {status:'RECEIVING_OUTCOME_UNKNOWN', released:true});
  assert.equal((await entry.deliverFactor()).authentication, 'UNVERIFIED');
  assert.deepEqual(await entry.readTerminal(), {terminal:false, authenticated:false, released:false});
  check('fixed owner entry constructs once and returns only stage and terminal status', () => assert.equal(operations.length, 2));
}

const correctionChecks = [
  ['malformed password Unicode does not consume the stage', async () => {
    const {adapter, operations} = receiverFixture();
    const request = original.passwordRequest;
    const {receiver} = await adapter.resolveReceiver(principal, request);
    const use = (value) => receiver.use({principal, request, credential:value, authorize:async () => true});
    await refusesUse(use({...credential, username:'PUBLIC\ud800'}));
    await refusesUse(use({...credential, password:'PUBLIC\udc00'}));
    const valid = {username:'PUBLIC\u{1f600}', password:'TEST\u{1f600}'};
    assert.deepEqual(await use(valid), {released:true, authenticated:false});
    assert.deepEqual(operations, [{op:'PASSWORD_USE', body:valid}]);
  }],
  ['factor expiry during carrier preparation refuses before exchange', async () => {
    let prepared = false;
    const binding = {...original.factorBinding, expires_at_ms:60_000};
    const {adapter, operations} = receiverFixture({assertFactorCurrent(binding) {
      return {binding, ...factorFlags, clock:prepared
        ? {...fixtureClock, latestMs:55_000} : fixtureClock};
    }}, {attempt:{...original, factorBinding:binding}, onPrepare(operation) {
      if (operation === 'FACTOR_USE') prepared = true;
    }});
    const request = original.passwordRequest;
    const {receiver} = await adapter.resolveReceiver(principal, request);
    await receiver.use({principal, request, credential, authorize:async () => true});
    await refusesUse(adapter.receiveFactor({value:factorValue, binding,
      assertFresh:async () => true}));
    assert.equal(prepared, true);
    assert.deepEqual(operations.map(({op}) => op), ['PASSWORD_USE']);
  }],
  ['a malformed acknowledgment cannot be replayed or authorize factor use', async () => {
    const {adapter, operations} = receiverFixture({}, {changeAck: (ack) => `${ack.slice(0, -1)}]`});
    const request = original.passwordRequest;
    const {receiver} = await adapter.resolveReceiver(principal, request);
    const stage = {principal, request, credential, authorize:async () => true};
    await refusesUse(receiver.use(stage));
    await refusesUse(receiver.use(stage));
    await refusesUse(adapter.receiveFactor({value:factorValue, binding:original.factorBinding,
      assertFresh:async () => true}));
    assert.deepEqual(operations.map(({op}) => op), ['PASSWORD_USE']);
  }],
  ['successful Host reconciliation reuses one same-attempt observation', async () => {
    const {createAutheliaPrivateHostEntry} = await import(entryUrl);
    let reads = 0;
    let current = true;
    const proof = {terminal:true, authenticated:true, released:true, evidenceId:original.passwordRequest.attemptId};
    const {native, operations} = receiverFixture({isCurrent:() => current, async readTerminal() {
      if (++reads !== 1) throw new Error('PUBLIC observation unavailable');
      return proof;
    }});
    const entry = createAutheliaPrivateHostEntry({original, native, hostOptions, allowedOrigin, createHost(options) {
      return {
        password: {async use(actor, request) {
          const {receiver} = await options.resolveReceiver(actor, request);
          const read = () => receiver.reconcile({principal:actor, request});
          assert.deepEqual(await Promise.all([read(), read()]), [proof, proof]);
          return {status:'AUTHENTICATED', released:true, authenticated:true};
        }},
        factorDelivery: {async deliver() {}, status() {}},
      };
    }});
    assert.deepEqual(await entry.usePassword(), {status:'AUTHENTICATED', released:true, authenticated:true});
    assert.deepEqual(await entry.readTerminal(), proof);
    current = false;
    assert.deepEqual(await entry.readTerminal(), {terminal:false, authenticated:false, released:false});
    assert.equal(reads, 1);
    assert.equal(operations.length, 0);
  }],
  ['an inconclusive Native terminal observation stays held without another dispatch', async () => {
    const held = {terminal:false, authenticated:false, released:false};
    const proof = {terminal:true, authenticated:true, released:true, evidenceId:original.passwordRequest.attemptId};
    for (const first of [() => { throw new Error('PUBLIC result lost'); }, () => held]) {
      let current = false;
      let reads = 0;
      const {adapter} = receiverFixture({isCurrent:() => current, async readTerminal() {
        return ++reads === 1 ? first() : proof;
      }});
      assert.deepEqual(await adapter.readTerminal(), held);
      assert.equal(reads, 0);
      current = true;
      assert.deepEqual(await adapter.readTerminal(), held);
      assert.deepEqual(await adapter.readTerminal(), held);
      assert.equal(reads, 1);
    }
  }],
];
let correctionFailures = 0;
for (const [name, run] of correctionChecks) {
  try {
    await run();
    count++;
    output(`PASS ${name}\n`);
  } catch (error) {
    correctionFailures++;
    output(`FAIL ${name}: ${error.message}\n`);
  }
}
assert.equal(correctionFailures, 0);

check('no process/network/private IO or subject logging attempted', () => assert.equal(effects, 0));
output(`PASS ${count} focused public checks; guarded effects ${effects}\n`);
