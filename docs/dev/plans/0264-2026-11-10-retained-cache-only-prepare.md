# P264: retained cache preparation without recovery

State: OPEN
Product lane: PL-PLATFORM
Consolidation: required
Work item: 1baker/work-tracker#81, claim 6759664409
Branch: platform/auracall-cache-only-prepare-20261110
Target: platform/ask-matt-dev-workflow-20261021
Base: 3622f7140c608fea9561f66bb52982d8106b3fca
Owner: Root native Source

## Current State

The restrictive `url` mode is implemented as `params.retainedCacheOnly=true`.
It validates genuine managed and Service ownership, existing lane configuration,
native child admission, inherited and lane policy before the original worker's
verified recorded-browser attachment. It never enters ordinary recovery.
Private preparation state binds the original selection, lane generation and
cached client. Failed/unknown worker attempts hold that cache; repeat success
reuses it without connecting again. Known preflight refusals preserve an already
ready cache. The authenticated socket's existing EOF signal cancels an in-flight
preparation. A private reply retains the pending marker until its response write
completes, so failed delivery cannot publish the cache. The local route derives
self-declared native identity; caller JSON
cannot grant registered authority. Independent receiving, installation and
old-owner preservation remain separate operations.

## Consolidated batch

Implement one restricted `url` preparation path that requires the current genuine
logical/formal session, profile, owner and exact target before connection. Reuse
native child admission, runtime drain, configured policy and owner-state fences.
Use the existing verified endpoint creator and original worker cache. No focus,
navigation, tab acquisition, target repair, recovery or browser launch is allowed.
The selector removes effects and grants no authority. Preserve failures and
unknown outcomes; a repeated valid preparation reuses the same client.

Non-goals: producer projection, AuraCall consumer/Auth changes, old-holder
release, ownership transfer, installation, runtime/browser/provider operations,
new public actions or wire protocols, and the deferred attachment-capacity debt.
Keep the original PR4 branch and incumbent dirty sources unchanged.

## Delivery sequence and budget

1. Pin this plan and active lane; inspect the existing owner admission seam.
2. Add public production-seam regressions with independently fixed outcomes.
3. Implement the smallest restricted route and pre-connect guards, then verify
   valid reuse and pre-connect refusals with disposable stores and loopback CDP.
4. Run affected focused tests, formatting, and production workspace Clippy once
   the Source is stable. Return exact Source pins and receipts for independent
   Standards, Spec and actual requested peer review.

All work uses the existing DEV-tab allowance; measured usage and remaining
allowance are UNKNOWN here, not renewed. Use the inherited 45-minute and
two-unsuccessful-attempt checkpoints. Focused public tests have a 60-second
execution target apart from compilation; each compile uses `cargo-safe.sh`.
Stop and return a precise seam decision if the current route cannot enforce the
contract without a broader interface. Source acceptance does not grant runtime
admission.

The tests were added during implementation. No behavioral RED of the frozen
base is claimed. The first compile found a disconnect return-type mismatch;
the first executable run found synchronous policy admission inside an async
runtime. Both were corrected before the passing fixture runs. Production
Clippy then required boxing the new worker command's Source selection to keep
the existing command enum bounded; no lint waiver was added. PR4 subsequently
merged into the existing platform integration branch at `10e5c04c`; this followup
keeps its original `3622f714` base and targets that integration branch without
fetch, reset, merge or rebase.

Receiving correction retains immutable `f76e7fff`. A real authenticated AF_UNIX
regression was RED on that commit's production bodies: EOF during the endpoint
barrier left the late cache usable. Before that run, only a `cfg(test)` real-router
fixture and the new socket test were added. The saved RED is
`/tmp/agent-browser-cache-only-socket-red-f76-20261110.log` (SHA-256
`de33bd4747a84751bcabdff57700fe557e681316472e26fe2b8bb0f72576547f`).
The correction passes EOF to the existing private cancellation fence and defers
READY publication until a successful socket write. The socket regression also
isolates response-write failure with the caller's write side still open, then
proves a delivered response supports genuine native attach/ledger/detach on the
same cached client without a second endpoint connection. Prior helper-abort
evidence remains component evidence; it never covered caller EOF on its own.

## Worker assignments

Root native Source is the sole writer for host/runtime/daemon, an owner-cache
helper if needed, service normalization/contracts, related tests and this plan.
Implementation and shared Rust builds are serialized. Independent receiving
reviews are routed by the lead after the Source freeze. No additional worker,
browser, credential, old-holder or provider assignment is made here.

## Evidence and exit

| Requirement | Evidence | State |
| --- | --- | --- |
| Selected Source branch and base | Parent-verified claim 6759664409; local clean branch at 3622f714 | VERIFIED |
| Missing/stale/expired/ambiguous/policy denial before connect | Production handler over normalized params; zero fixture endpoint accepts for selector, owner, child, inherited policy/domain/confirmation, missing lane and changed-config refusals | PASS |
| Original verified cache creation and repeat reuse | Real verified-endpoint creator with synthetic physical binding; one loopback connection, identical cached client; production authority issue/confirm/attach/ledger/detach | PASS |
| Zero launch/recovery/focus/tab acquisition/navigation | Restricted Source path; loopback frames refuse create/activate/navigate/close/window/input methods; no real browser launched | PASS, SOURCE/FIXTURE ONLY |
| Failure/unknown retention and no silent retry | Empty target inventory, real receive timeout, direct cancellation and authenticated socket EOF/write failure at an endpoint barrier; late cache capture and retries refused | PASS |
| Source gates | Corrective 44 native-broker tests and 13 daemon tests; formatting check; production workspace Clippy with warnings denied; diff hygiene | PASS |
| Independent receiving | Standards/Spec and requested peer review by lead | PENDING |
| Old-holder release and actual adoption | External owner/operator admission | NOT RUN |

Final affected runs: `native_broker` 43 passed in 17.24 seconds and
`native::service_request::tests::` 37 passed in 10.37 seconds. They overlap in
three native-normalization cases. The fixture replaces only physical
profile/process association and browser protocol replies; authoritative
disposable stores, native child rules, private endpoint connection, original
worker, policy, publication, Controller and durable ordered attach ledger are
production implementations. No actual owner, target or provider was qualified.

Corrective final runs supersede the native count above: `native_broker` 44 passed
in 18.13 seconds and `native::daemon::tests::` 13 passed in 12.54 seconds. The
authenticated socket regression passed in 0.31 seconds. Formatting, production
workspace Clippy (16.70 seconds, warnings denied) and diff hygiene pass. The
unchanged normalization suite's earlier 37-case evidence is retained, not rerun.
Independent Standards/Spec receiving of this correction remains pending.

Close this Source plan only when the scoped implementation and Source evidence
are complete. Report the precise remaining receiving/runtime gates separately.
