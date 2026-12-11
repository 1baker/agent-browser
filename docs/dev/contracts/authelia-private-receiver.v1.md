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

## Native use bodies and replies

The Native use gate decodes a host-to-Native frame against the owner's exact
outstanding header. That snapshot binds the body to the original context,
attachment, deadline reference, peer nonce, sequence and reply reference. The
owner supplies the current durable phase. The body is a UTF-8 JSON object with
exactly the named fields, all required. The gate refuses arrays, unknown or
duplicate fields, malformed UTF-8, a BOM and trailing JSON values.

| Request | Required phase before intent | Exact body |
| --- | --- | --- |
| `PASSWORD_USE` | `Reserved` | `username` and `password`, both strings. Username is 1–512 UTF-16 units and excludes U+0000–U+001F and U+007F. Password is 1–4096 UTF-16 units. |
| `FACTOR_USE` | `PasswordAcknowledged` | `code` is six ASCII digits in a string. `validFrom` and `validUntil` are nonnegative safe JSON integers in milliseconds. `validFrom` aligns to 30,000 ms and `validUntil` is exactly 25,000 ms later. |

The factor bounds match the dedicated agent's 30-second period and the
existing 5-second exclusion at the end of that period. Actual currentness still
requires qualified time evidence at use. The gate returns private typed values
for the original attempt only, or `PRIVATE_PIPE_FRAME_HELD`. The caller keeps
the typed values and wire bytes out of public responses and logs. Parsing
leaves the durable journal untouched. The owner must recheck authorization,
attachment and time and record the durable intent before any private effect.

Native-to-host replies use the same operation and are bound to the outstanding
request by the owner. `PASSWORD_USE` returns
`{"released":true,"authenticated":false}` in `PasswordAcknowledged` only.
`FACTOR_USE` returns `{"private_input_ack":true,"private_submit_ack":true}` in
`FactorAcknowledged` only. Those phases require a trusted effect collector and
durable bookkeeping. An invalid phase or unrelated operation yields
`PRIVATE_PIPE_FRAME_HELD`.

`TERMINAL_READ` and `RECONCILE_READ` return the safe held reply
`{"terminal":false,"authenticated":false,"released":false}` in this slice.
Positive reconciliation requires independently verified B3 evidence for the
same original attempt, with `terminal`, `authenticated` and `released` all
`true` and `evidenceId` equal to the original attempt ID. A stage acknowledgment
or safe journal terminal alone leaves the result held. The positive proof
collector, carrier, trusted phase binding and qualified clock are separately
owned dependencies. The Source tests use synthetic inputs and establish no
installed or live readiness.

## Public golden and checks

The trusted host supplies `allowedOrigin` from deployment configuration when
creating the host entry. Use an exact HTTPS origin such as `https://example.org`.
The receiver rejects attempts when the origin is absent, malformed, or differs
from the original password request.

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

The runner resolves Node 24.22.1 on PATH and verifies SHA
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

The pure codec includes no IO worker, child launcher, private action controller,
receiver or installation. The later durable restriction slice below is separate.
PM released archived historical browser/client/runtime/catalog bytes; that
shared dirty checkout stays untouched. Root recovery.rs remains excluded; its
common Native construction paths inherit the restrict-only factory. Operational closure must pin
actual source images, private endpoints, owner authority, current credentials,
clock, original attempts and B3 same-session level-2 verification before use.

## Durable Native restrictions, bounded Source slice

The Linux CLI installs one immutable, restrict-only CDP factory before ordinary
routing. Fresh Native clients inherit the journal restriction before URL/socket
construction. A constructor with the actual verified Native profile uses that
scope; an unqualified endpoint checks all retained scopes and refuses if any is
held. URL aliases, requested selector JSON and fresh random IDs are never scope
clearance. Physical profile aliases canonicalize to the same key; a missing
leaf does not mint a new key. The captured retained client supplies its actual
profile, PID/start/boot/executable and formal browser/tab creation identity for
the instance/generation digests. This metadata is not task authority.

The private journal lives below the existing Native task-authority ledger root.
Only nonsecret identity/original/evidence digests, fixed schema and phase enums
are stored. Root creation walks anchored directories without following symlinks,
uses current-owner 0700 directories and 0600 single-link regular files, syncs new
directory entries and files, and takes nonblocking cross-process locks. A bounded
closed-schema scan refuses malformed, partial, oversized, unsafe or orphan-stage
state. Failed live-writer store observations/updates are sticky HOLD, even if a
partial artifact later disappears. An original reservation is exclusive and durable before its caller can
proceed; destructor, reconstruction, changed generation, disconnect and UNKNOWN
never delete or reset it. Terminal transitions are ordered bookkeeping for a
trusted future collector, not evidence that the requested transition happened.
Known-safe bookkeeping requires a terminal evidence digest and cannot convert
UNKNOWN into success. No receipt is backdated over a missing effect result.

Ordinary commands, cached-client checks, endpoint resolution, new construction,
reconnect, frame/cache/tab publication, queued websocket/DevTools forwarding and
recording consult the same restriction. RAII leases cover the full actual
activity, including awaited publication, not a check followed by an unlocked
send. Active recording holds the lease between frames. A qualified unrelated
profile remains usable. Ambiguous endpoints cannot borrow another profile's
clearance. Safe terminal bookkeeping may permit ordinary commands, but public
projection remains conservatively fenced for the profile after any private
reservation. The old client-bound permit still cannot authorize a replacement.

Journal writer and terminal mechanics are real, fixture-tested code, but their
production caller is intentionally not connected in this slice. Narrow unused
writer allowances identify that boundary. The later original private carrier
must join genuine owner/lease/action admission, reserve this journal before
private fields, and collect real effect/safe-terminal evidence. No public command
can reserve, clear or complete an epoch. Independent desktop/provider capture
exclusion remains unsupported until an actual cooperating producer is bound;
an empty journal or local registry never proves those F3 predicates. Non-Linux
private epoch writing refuses; its ordinary browsing behavior is preserved and
is not private readiness. No migration, reset, automatic retry or new grant is
provided.

Public controls compose the real journal with a real CDP client and a loopback
fake peer. They test restart/alias/new-generation HOLD, shared/exclusive lifetime
races, malformed/unsafe stores, terminal ordering and pre-socket refusal. One
process-global factory control is marked ignored in ordinary runs and must run
alone with its exact filter; this avoids mutating other tests' default factory.
The existing transport suite covers the additional publication-lifetime guard.
No real browser, Native endpoint, credential store or provider is used. These
Source checks do not qualify installed runtime or a live sign-in.

## Pure Native wire counterpart

`cli/src/native/guarded_broker/private_receiver/channel.rs` is the internal Rust
counterpart to the unchanged JS codec. It exposes only a closed typed `Header`,
`encode(header, payload)` and `decode(frame, expected)` within the private Native
module. The fixed ten fields, version, UTF-8/u32BE text and u64BE integer order,
digest/deadline/direction/operation rules and header/body bounds above are the
same. Deadline length counts UTF-16 units for JS parity; decoding is strict UTF-8
and preserves BOM/code points without normalization. Every expected field must
match before a copied opaque body is returned. Checked slices and length bounds
precede untrusted-field/body copies. Native error Display and Debug contain only
`PRIVATE_PIPE_FRAME_HELD`, with no input or nested cause. Header/frame types have
no Debug/Serialize implementation that could accidentally project private data.

The frozen public fixture is read by Native tests at compile time; it is not
regenerated or edited. The actual JS serializer's bytes are decoded by this
Native module, and Native serialization must equal every byte of that same
frame and its recorded PUBLIC-only SHA. Meaningful controls also cover all
binding fields, malformed/truncated/oversized/trailing framing, invalid UTF-8
versus replacement text, UTF-16 bounds, closed operations/clock directions,
OPEN body rules, u64 precision, opaque/copy boundaries and fixed failures.
Repeated test runs are not additional independent controls.

This module does not open/read/write a pipe, create a worker/child/socket/store,
read a clock or credential, admit a sequence/phase, reserve an epoch or certify
an identity. Parsing the same bytes twice is possible: the trusted original
owner's state machine must consume the actual operation and refuse replay.
Expected headers come from that separately admitted protected outstanding state,
never from wire/caller JSON. The narrow unused-module allowance explicitly
marks the production carrier as unbound. Real private endpoint construction,
root/source/action/lease/currentness, clock/capture exclusion, password/F3/B3
semantics and operational acceptance remain independent required work.
