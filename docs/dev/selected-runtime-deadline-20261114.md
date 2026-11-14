# Selected preserving-transition deadline

WORKFLOW v2; AU81-BP-DEADLINE on personal work-tracker#81. Decisions: none open.

## Problem

A stage can enter just before its selected deadline, wait for retired ports,
then start a successor and publish/release after expiry. Stage-exit checks are
too late. Nested qualification and publication also contain blocking children.

## Solution

Require one absolute `deadline.expiresAt` (epoch milliseconds) at transition and
finish entry. Bind it once, retain a monotonic remaining-duration ceiling, and
record its expiry with the original transaction. Finish must match that expiry.
Pass the same context to every selected adapter, required capability proof and
physical publication guard. Check after qualification and immediately before
dispatch/commit; cap children and waits to positive remaining time and their
existing limits. Never pass timeout zero. Deadline checks are dispatch fences,
not proof that an already issued systemd/kernel operation was cancelled.
Selected synchronous children use the built-in timeout with SIGKILL for the
owned helper; no watchdog, remote cancellation or rollback is implied.

## User stories

- The selected owner gets no later start, publication or drain release after a
  blocking qualification exhausts the window.
- Partial journals and retained drains remain inspectable without replay,
  automatic compensation or a claim of rollback.
- Ordinary unselected installation retains its existing behavior.

## Implementation decisions

Only selected deadline hunks in runtime transition, drain, runtime, continuity,
passive capability, focused tests and one internal deadline helper are selected.
Physical publication/ingress locks carry the context to nested commits even if
a nested caller omits its optional parameter. A conflicting context refuses.
Terminal evidence and owned-lock/temporary-file cleanup can complete after
expiry; those do not permit runtime mutations. Selected publication failures
rethrow without the ordinary installer's compensating restore/restart path.

For an explicit valid transition ID, non-activating publication and selected
deadline, defer optional skill synchronization and broad post-install status
(including provider probes). Return `status: null` and name both deferrals.
Do not schedule them or claim readiness/synchronized skills. Required candidate,
unit, production/default-development preservation, retained continuity, passive
capability, ingress and drain checks remain mandatory. Failed/unknown required
observations cannot establish unchanged state. Ordinary installation is unaffected.

Generic read-only and ordinary installer helpers retain optional deadlines.
Transition/finish and their real effect factory require the selected context;
old callers, including the unchanged CLI transition commands, fail closed until
an explicitly selected caller supplies it. The fake `now` seam supports offline
tests; the real operator supplies only its originally selected absolute expiry.

The real effect factory returns an immutable adapter bound to the exact deadline
and a captured environment. Entry validates both before realm qualification or
any adapter call. Construction is data-only; entry qualifies the realm only after context
validation and still before publication locking. Direct method use also qualifies. Unbound adapters are accepted only in the explicit disposable fixture mode,
and copied real methods cannot masquerade as that fixture seam.

The selected orchestration context is additionally enforced at every real-method
invocation, before checking the adapter's own deadline or qualifying its realm.
Inheritance and forwarding closures therefore do not evade the context binding.
Async-local propagation keeps callbacks created within orchestration bound after
its synchronous return; nested orchestration cannot replace that context. Direct
method calls outside orchestration retain their own captured deadline/environment.
This is a supported call-chain contract, not a sandbox for arbitrary callbacks.

A selected process census must not omit a positively identified relevant process
when its stat metadata is unreadable or invalid. Only an ENOENT/ESRCH read followed
by confirmed process-directory absence counts as an exit. Permission/I/O errors,
a still-present PID and failed absence checks refuse. Ordinary census callers keep
their prior tolerant behavior. This is a required observation rule, not global
quiet or exclusion evidence. The public census reader accepts disposable I/O
observations for focused tests; runtime snapshots retain the real defaults.

## Testing decisions

Retain actual predecessor RED for D-1s plus ten-second port wait, then corrected
GREEN through public fake effects. Cover expiry after every major effect,
qualification overrun, nested physical drain/ingress commits, child clamping,
missing/changed context, partial evidence, optional-work deferral, required
observation failures, and unchanged ordinary behavior. Run focused disposable
fixtures only. Final-head independent native Standards/Spec and actual existing
Claude review remain required; author checks alone do not qualify Source.

## Out of scope

No actual candidate execution/build, installation, service/browser operation,
Native admission, policy query, provider/Send/WAIT or Dot effect. The old sealed
candidate remains bound to its original build Source. These JavaScript operator
changes neither relabel it nor prove executable-closure compatibility. Preserve
the frozen predecessor operator; later replacement closure must pin reviewed
operator Source, candidate proof, exact request/invoker/guard and one selected
deadline. Source acceptance is separate from that operational review and any
precise future effect selection. No retry, new actor, grant or allowance.
