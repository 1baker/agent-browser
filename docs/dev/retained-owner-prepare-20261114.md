# Prepare the existing owner lane before admission

Product lane: PL-PLATFORM. Work item: personal 1baker/work-tracker#81.
Claim: AU81-PI. Base: 234a4d5f. Source only, with no deployment or runtime use
selected by this document. Ask Matt: scoped implementation and public-interface
TDD. Grill: none open. Independent final-head Standards, Spec and actual Claude
review are required before merge; author checks do not replace those grades.

## Problem

An existing-only policy inspection must refuse a missing control lane. The
guarded owner constructor currently continues into admission, so an invalid or
expired admission cannot safely be used to initialize the lane. Static limits
also do not establish the lifetime stored by a particular shared native host.

## Solution

Expose an explicit private `service owner-admission prepare` stop through the
existing authenticated runtime host. It commits the same owner lane without
admission, once consumption, retained-cache acquisition, URL observation or
browser attachment. Shared native host construction is separately explicit.
Only that actual host can supply its stored lifetime and instance identity.

## User stories

1. An owner can establish the matching original control lane without spending
   a finite admission to discover readiness.
2. An operator can request shared-host construction deliberately and bind its
   actual stored lifetime to that same host and committed lane configuration.
3. A failure reports possible earlier construction effects without pretending
   to roll them back or replacing another owner's configuration.

## Implementation decisions

The closed `agent-browser.retained-owner-prepare-request.v1` contains `scope`
and required boolean `constructSharedHost`. `scope` uses the existing strict
retained-manager request shape: exact native/formal session, browser, profile,
tab, target and service/agent/task, bounded actions/origins, and an optional
genuine expected lane generation. An expected browser-worker generation is
refused because preparation does not qualify that actor. The scope is context,
not permission. No expiry, admission ID, capability, script, budget or lifetime
value is accepted. Input is a bounded owner-only, single-link, no-follow file.

The CLI preserves actual parsed native policy, confirmation and domain inputs,
binds the original profile and session, sets reconciliation and monitoring to
zero, and sends one bounded authenticated existing-endpoint exchange. It does
not ensure/start a daemon, retry, or choose a policy or lifetime. The router
reuses the existing conflict-refusing constructor. A conflicting or uncommitted
lane is held. Concurrent requests cannot silently replace the committed config.
The committed zero values remain unchanged; the daemon maps zero to an absent
worker timer so disabling background work cannot create a zero-period interval.

Before construction, read the existing native database/catalog and formal
owner records without migrations. Match the original resource/subject and
profile allocation. Recheck those bindings, the committed lane and generation
before reporting success. A missing owner is never bootstrapped.

Lane construction starts a control worker and local stream listener and writes
stream metadata. These are effects, even though no browser is attached. When
`constructSharedHost` is true and the shared host is absent, its normal Source
constructor can open/migrate stores, initialize catalog/retention metadata and
start the browser-session runtime thread. It must not select or attach a
retained browser, acquire a cache, observe a page, admit a task or renew a lease.
When false, an absent shared host stays absent and no lifetime is reported.

The result binds the request, runtime-host process, committed lane generation
and configuration fingerprint. A present shared-host witness contains an
instance generation created by its constructor and the lifetime stored in its
manager configuration. These are observations, not capabilities or independent
attestation. A control worker, runtime thread, retained browser actor and
attached browser are different states. The result grants no policy allowance,
retained-worker readiness, browser currentness, aggregate allowance or Native
admission. Real per-use policy and authority guards remain unchanged.

Failure reports the definite stage and possible earlier effects. Stream,
metadata, worker or store work may have happened before an error. There is no
automatic rollback, cleanup, retry, once refund or recursive renewal. The
existing effect-policy read remains strictly non-constructing.

## Testing decisions

Keep the predecessor parser RED, then corrected GREEN. Exercise the real
authenticated dispatch and constructors with public disposable native/formal
records. Prove the stop without an admission file, URL/CDP callback or browser
client. Cover wrong owner/session/profile, conflicting/uncommitted config,
same-config reuse, generation drift and concurrent construction. Retain a real
partial-construction failure without claiming rollback. Read a known non-default
lifetime from the same constructed host; never derive it from request data.

Use guarded focused provider-free Rust checks, final formatting and strict
workspace Clippy, then the affected documentation/governance checks. Existing
independent native contexts and actual Claude review the final exact head.
Record Standards and Spec separately. No live test or installed-command probe
qualifies this Source change.

Author evidence: the predecessor parser assertion failed semantically and the
same assertion passes after implementation. The final retained-owner selection
passes 53 tests, including 12 preparation tests; the separate manager-policy
selection passes 9 tests. Formatting, strict workspace Clippy, architecture and
documentation checks, and the documentation production build pass. Disposable
fixtures create local stores, workers and listeners; no owned runtime, browser
or provider is touched. Repeated runs are not additional distinct test cases.
An independent Spec review identified a zero-timer constructor failure at the
first candidate. The actual prepared-worker metadata regression reproduced it
before the correction and now passes, preserving prior once records and the
explicit disabled configuration. The original failed candidate remains retained.

## Out of scope

Root implementation or R7 changes; actual initialization, policy query/retry,
policy/lifetime changes, cache/browser work, rollout, admission/once, Root WAIT,
MCP or provider submission; Dot work; new actors or funding. Original abandoned
UNKNOWN, old markers and unused successor remain untouched. A reviewed Source
merge does not install or authorize the preparation command.
