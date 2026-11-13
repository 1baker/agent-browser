# Current retained-manager policy evidence

Product lane: PL-PLATFORM. Work item: personal 1baker/work-tracker#81.
Claim: AU81-MP, based on 2f81f3b7. Source qualification only; installation and
runtime execution require their own supported selection.

## Problem and acceptance

An owner preparing a finite browser exchange has the stored profile ACL but
cannot truthfully bind the actual retained worker's action policy,
confirmation requirements and domain filter. A caller configuration or a
Source consequence ceiling does not supply that evidence. Spending a finite
admission to discover it loses the useful receiving window.

The owner must be able to inspect the actual existing lane and browser worker
without creating or loading a lane, host, cache or browser, attaching CDP,
refreshing activity, renewing a lease, or creating a task/admission/once record.
Missing or changed ownership, worker, generation or policy must refuse. Existing
per-use policy, authority and custody guards remain authoritative.

## Chosen interface

Use the existing authenticated local runtime-host transport and private owner
command group:

`agent-browser --session <existing-logical-name> --json service owner-admission effect-policy <private-request.json>`

The CLI sends one bounded existing-endpoint exchange before ordinary daemon
startup. It does not retry, ensure/start a host, or install a transport.
This contract covers the standalone private command. Root's selected operation
must not wrap it in generic batch, whose ordinary startup behavior is outside
this metadata-only path.

The versioned closed request contains `schemaVersion`, the exact `sessionName`,
`sessionId`, `browserId`, `profileId`, `tabId`, `targetId`, the existing
`serviceName`/`agentName`/`taskName`, a nonempty bounded `actions` array and
`origins` array, and optional expected lane/worker generation values. There is
no expiry, effect budget, script body, capability or admission ID. The private
input must be a bounded regular owner-only file; unknown fields refuse.

The router selects only an existing committed lane and already-loaded native
host. Its actual committed profile/name configuration and native/formal resource/subject membership must agree. Inspection may
describe an expired retained owner's policies, but grants no usable lease.
The real browser runtime actor reads its own manager state; it must not build
a replacement state from the request. Its opaque worker generation and the
lane's generation bind the answer. The router rechecks the source selection
before returning it.
The lane witness is constructed from the same registry snapshot whose
commitment/profile/name were checked; a replacement fails its existing
generation/current-configuration checks instead of supplying another snapshot.

The response identifies the exact request/scope, generation values,
observation time and scoped decisions from **both** actual policy layers:
the committed lane and retained browser worker. The request fingerprint hashes
the typed request serialized by the server (not the input file whitespace). Policy rules are reloaded from
their actual selected source with bounded reads. Confirmation and domain
decisions remain separate. `task_authority_issue` may require its existing
staged confirmation; that never authorizes the subsequent `confirm` action.
No policy file path, credential or unrelated browser/account inventory is
exported. Missing/unreadable policy is unavailable, never default allow.

The result is current policy evidence, not a capability or a reservation.
It does not establish browser/account/Pro/current-URL readiness or aggregate
actions/evidence/wire allowance. Root owns the caller/postcapture accounting.
The actual Native commands still repeat all ordinary guards at use.

## Public fixture shape

For a synthetic owner/browser/tab fixture, ask for `evaluate`,
`task_authority_issue`, `confirm`, `tab_handle_refresh` and `broker_attach`
on origin `https://example.test`. A caller's permissive configuration with an
actual worker policy denying `evaluate` must return a denial for that action.
A confirmation requirement or blocked origin must not become an allow.
Replacing the worker or lane must change/refuse the expected generation.

## Bounded plan and verification

1. Freeze this interface and demonstrate the old CLI's metadata-query refusal
   with a public parser regression (RED).
2. Implement the typed reader, existing-only router/worker path and CLI branch;
   test actual policy disagreement, confirmation/domain refusal, policy
   unavailability/drift, generation/resource mismatch and no cold fallback.
3. Run focused provider-free checks through cargo-safe, final formatting and
   strict workspace Clippy. Review Standards and Spec independently at the
   exact head and obtain actual Claude review before Source merge.

No live browser, helper, Native admission, receiving wait or provider use is
part of this Source batch. Original and consumed Native records are unchanged.

## Alternatives and limitations

Reusing the profile ACL was rejected because it is a different policy plane.
Using caller flags was rejected because an existing committed lane and cached
manager need not have that configuration. A preliminary admission was rejected
because it consumes the finite receiving window. A new service, transport,
policy authority or aggregate-budget API is unnecessary for this evidence port.
Observations can become stale immediately; later operational composition must
revalidate the actual named target and current policies without weakening the
per-use guards.

## Source validation

The predecessor CLI rejects the new metadata verb (saved RED). Nine focused
public synthetic tests pass, including the authenticated production dispatcher
through the existing host and actual worker actor, worker-versus-caller policy
disagreement, unchanged formal records, confirmation/domain/drift refusals,
closed input and private-file/FIFO constraints, and bounded correlated socket
responses. Formatting, strict workspace Clippy, lease-authority architecture
and Remote View documentation checks pass. No live policy query, browser,
helper, admission or receiving operation has been performed.

The existing whole-tree validation selector also recommends unrelated kernel,
workstation and installer suites from broad file filters; their behavior and
files are unchanged here. The docs change uses only static paragraphs and inline
code; a docs-site dependency installation/build is not part of this slice.
Exact-head native Standards/Spec and actual Claude review remain required.

A native Spec review at predecessor `5c734980` found that generic disconnect
cleanup could recover an unrelated pending Service transaction after inspection
refused it. The new authenticated pending-transaction regression reproduced
that write (RED). Policy-only transports and their empty/authentication-failed prefixes now skip
recovery-capable disconnect persistence because they cannot own children.
Authenticated ordinary/mixed transports retain their original child cleanup.
The regression uses the genuine pure prepared-transaction constructor and
checks untouched pending/store/registry bytes and genuine
ordinary/mixed child disconnection. The predecessor failure remains recorded.
