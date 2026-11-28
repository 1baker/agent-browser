# Authelia private inherited-pipe frame v1

Product lane: PL-PLATFORM. Work item: [work-tracker #294](https://github.com/1baker/work-tracker/issues/294).
This is the pure codec tranche of the accepted R7 carrier, not a complete receiver.

## Scope and trust

`packages/client/src/authelia-private-owner-channel.js` exports
`serializePrivatePipeFrame(header, payload)` and `parsePrivatePipeFrame(frame, expectedHeader)`.
Both are synchronous, stateless and have no IO. Their import creates no worker,
process, connection, store, grant or registration. This module is not exported by
the public client package or wired to the daemon.

The trusted owner must independently establish the original private endpoints,
caller, Native identity and attachment, source admission, clock and deadline,
phase, private-window/capture exclusion and durable once state. The parser's
expected header comes from that protected outstanding operation, never the wire
or caller JSON. A matching frame proves framing and correlation only. In
particular, parsing the same bytes twice is possible and never supplies replay
admission. Full #294 and the parent sign-in goal remain PARTIAL.

The selected R7 carrier is inherited private pipes. It removes the r6 listener,
Rust socket bridge and HMAC exchange. This wire version is therefore distinct:
`authelia-native-private-pipe/v1`. Do not accept the socket version, prepend its
`ABPR1` prefix, or treat the absence of a MAC as permission to use ordinary
stdio, a discoverable listener or an unqualified endpoint. The real endpoint
provenance and owner checks remain required before credential dispatch.

## Encoding

One frame consists of a four-byte unsigned big-endian header byte length, that
many header bytes, and exactly `payloadLength` body bytes. Maximum header length
is 16,384 bytes; maximum opaque body length is 65,536 bytes. Every text field is
its four-byte unsigned big-endian UTF-8 byte length followed by the exact UTF-8
bytes. Each integer below is unsigned 64-bit big-endian, with no platform layout
or enum ordinal. There is no JSON header, map ordering or normalization.

The fixed order is:

| Field | Encoding and validation |
| --- | --- |
| version | Text, exactly `authelia-native-private-pipe/v1` |
| originalContextDigest | Text, 64 lowercase hexadecimal characters |
| attachmentBindingDigest | Text, 64 lowercase hexadecimal characters |
| originalDeadlineRef | Nonempty text, at most 512 UTF-16 code units / 2048 UTF-8 bytes; no C0/C1 controls or unpaired surrogates |
| peerNonce | Text, 64 lowercase hexadecimal characters |
| direction | Text, `host-to-native` or `native-to-host` |
| sequence | u64 |
| replyTo | u64 |
| operation | Text, closed operation set below |
| payloadLength | u64, bounded by the body maximum and equal to actual remaining bytes |

JavaScript integers use `bigint` in the inclusive range zero through
18,446,744,073,709,551,615. Numbers, strings and coercion hooks are refused.
UTF-8 decoding is fatal on malformed/overlong encodings, with BOM preserved as
text rather than silently stripped. The header must end exactly at its declared
boundary; duplicate/unknown fields have no representation and trailing bytes
are refused. A host-to-Native `OPEN_ORIGINAL` request has an empty body.

Host operations are `OPEN_ORIGINAL`, `VALIDATE`, `PASSWORD_USE`, `FACTOR_ADMIT`,
`FACTOR_CURRENT`, `CLOCK_READ`, `FACTOR_USE`, `TERMINAL_READ`, `RECONCILE_READ`.
The only additional operations are `CLOCK_SAMPLE_REQUEST` from Native to host
and `CLOCK_SAMPLE_RESPONSE` from host to Native. Their actual outstanding
request/phase/deadline linkage is still the owner's responsibility.

## JavaScript boundary

The header and expected header are closed own-data records with exactly the ten
fields above. Only Object.prototype or null prototypes are allowed. Proxy,
accessor, missing, unknown and symbol properties are refused without invoking
caller hooks. Input frames and bodies must be genuine, non-subclass Node Buffers
with fixed non-shared ArrayBuffer backing. Captured internal getters and byte
operations avoid shadowed input properties/methods. Shared and resizable backing
is refused. Caller inputs are copied; returned bytes do not alias the input.

The parser validates the complete bounded frame, compares all ten decoded
fields to the trusted expected snapshot, then returns a frozen
`{ header, payload }` wrapper. `header` is frozen with null prototype; `payload`
is an independent Buffer. The caller must keep this result entirely on the
private path and never hand it to a public response serializer. Header/body
errors throw only `Error('PRIVATE_PIPE_FRAME_HELD')`, without a nested cause or
input value. A future carrier must consume the original attempt appropriately
on partial input/EOF/refusal; the codec itself owns no journal or retry loop.

Opaque bytes are intentional here. Password username/password and factor
code/validFrom/validUntil closed schemas, their tighter bounds, acknowledgments,
currentness, semantic sequencing and terminal B3 verification remain separate
required layers. This codec supplies none of those permissions or proofs.

## Public golden and checks

The retained fixture is `scripts/fixtures/authelia-private-pipe-v1.json`.
Its frame was emitted by the actual JS serializer under the guarded harness,
then matched byte-for-byte to the independent Python worked encoding. All
fixture identifiers and the body `PUBLIC` are synthetic. The frame SHA-256 is
`dcf4f97e23a9cef50ecacc446d7de24a8f09aea2eae3e29b025a35ea900ae9ca`.
The fixture stores u64 values as decimal strings for JSON portability; runtime
header values must be bigint. The frame has no credential-value digest.

Run the focused public checks:

```sh
pnpm exec python3 -I scripts/test-authelia-private-receiver.py --evidence-dir /tmp/authelia-pipe-codec-public-evidence
```

In plain English: this checks the pure frame format with made-up data and writes
public test receipts to the named directory. It does not contact a browser or
LastPass, read credentials, or install anything.

The runner verifies pinned Node24.22.1 SHA
`e32e2d16081cf644f88392934288086e7662529d0d43277c34f7aad2207cfafb`,
sets a minimal environment, denies new Internet sockets with seccomp and checks
Source/test hashes before and after each invocation. Node permissions deny
process creation, workers, native addons and writes. Before subject evaluation,
the JS harness reads only its exact public Source and fixture, then denies
filesystem, process, network and logging APIs. It evaluates those actual Source
bytes as a data module to avoid whitelisting Node's filesystem loader. This
tranche has builtin imports only and no import.meta/relative-load semantics.
The harness is evidence for this subject, not a hostile same-UID sandbox.

Focused checks cover the actual serializer/parser, independent golden,
correlation/reflection, copy isolation, u64 bounds, text/UTF8 and size bounds,
truncation/trailing fields, closed records, Proxy/getter refusal and zero subject
effects. Real transport, private endpoints, workers, Native lifecycle, browser
input and live login are not tested. Existing accepted host/F3 suites are reused
on their unchanged graph; their test counts are not added to this suite.

## Remaining integration boundaries

No phase machine, IO worker, child launcher, Native controller, receiver or
installation is included. The accepted daemon/recovery reconnect callers still
need a real persistent fence and per-file ownership disposition. Known foreign
dirty browser.rs/client.rs, Root recovery.rs and the dirty lane catalog are
untouched; an isolated copy does not release them. Operational closure must pin
actual source images, private endpoints, owner authority, current credentials,
clock, original attempts and B3 same-session level-2 verification before use.
