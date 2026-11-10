# Local native guarded-broker compatibility

Product lane: PL-PLATFORM
State: OPEN
Work item: 1baker/work-tracker#81, AB-LOCAL-GUARDED-BROKER-20261109
Branch: platform/auracall-native-broker-compat-20261109
Target: platform/ask-matt-dev-workflow-20261021
Base: 028471e8ede78af9d3ea0ae9f15f65e0af589750

The selected native attach implementation returns direct-CDP data. AuraCall's
guarded consumer requires a six-field opaque attachment, broker-issued task
authority and native command/events/detach. Socket routing and a valid handle
alone cannot complete the original exchange.

Implement the existing guarded protocol through the current cached retained
runtime. The older committed implementation at c78f7515 provides Source
reference, not a replacement runtime or permission to copy its actions file.
The separate Claude producer claim owns inventory, model and logical-name
projection. Those files and the incumbent dirty checkout remain untouched.

## Required result

- Decode the actual existing consumer frames and compare all six binding fields.
- Obtain current native owner/profile/process/session/target evidence from the
  recognized retained creator and reader; caller JSON supplies no authority.
- Use existing native admission plus consumed, exact task authority before each
  command. Preserve currentness checks, uncertain outcomes and no replay.
- Keep command/event/detach state bound to the original cached client and
  generation. Expose no endpoint and never launch, discover or migrate a target.
- Route private broker controls without ordinary-session automatic acquisition,
  tab creation or a second controller. Keep ordinary operation unchanged.
- Test the production-used dispatcher and public synthetic transport mechanics;
  run relevant native checks and exact-head native/Claude review before merge.

## Implementation progress

The closed protocol decoder, exact binding checks and attachment-local replay
accounting pass nine focused provider-free cases. The accounting preserves
consumed commands after known or unknown outcomes, lets passive reads proceed
while a command waits, and holds cleanup when effects are uncertain. A focused
regression caught growing cleanup history; the corrected final run
passes all nine cases. Repeated runs add no unique coverage.

The existing HTTP/MCP normalizer now forwards the three native task-context
fields as command data only. Its schema and field-role ledger stay paired.
The exact attach request failed on the predecessor's unknown-field guard;
the corrected focused cases and all 36 normalizer cases pass. Existing attach
policy and stale-handle refusals remain in force. This closes a Source seam,
not native issuer admission.

## Current integration

The private daemon dispatcher now reaches the existing retained host and cached
manager without ordinary acquisition, recovery or target switching. A private
lane witness checks its original registry generation and policy before and
after work. The managed logical name and formal Service owner are checked
separately: `logicalSessionName` routes, while `sessionName`, owner, lease and
trace identifiers remain formal. The producer owns the additive browsers-list
projection; this branch independently checks it against current owner tables.

Native admission keeps profile child permissions, active connection custody,
Service owner expiry, physical profile/process/boot identity, cached client/page
identity, runtime drain and configured policy checks. Task issue stages a durable
single-use confirmation; only its consumed stored command issues an ordered
plan. Authority publication fsyncs the file and directory, and a private file
lock serializes ledger mutations across host processes. No ledger lock is held
while a browser command awaits. Events have an independent bounded receiver;
dialog resolution does not wait behind the command it unblocks. Unknown command
or outcome-publication effects leave the consumed step and attachment held.

The final focused run has 40 passing provider-free cases, including one positive
production-dispatch integration case. Earlier repeats add no unique coverage.
The integration uses disposable authoritative stores, real child admission,
durable confirmation/ordered ledgers, original worker/cache identity and a
loopback WebSocket. Physical browser/profile association and the CDP peer are
synthetic. Final independent native/Claude review remains open before merge and
controlled runtime adoption; no real browser operation or provider Send occurred.

## Integration review corrections

The additive producer projection is merged from reviewed PR3 (`a297503e`).
Native review of the dispatcher found three first-exchange defects: fresh
authority created a competing custody connection, command admission inherited
the attach URL, and a known unsupported method left request accounting pending.
The correction borrows the attachment's original private controller for fresh
authority, rechecks the incoming selectors against genuine current owner tables,
and fences detach while that control is pending. Unknown command outcomes still
refuse new control. A later command builds its own URL selector; only navigation
sets one. Mapping/encoding refusals finish known no-dispatch accounting while
retaining the consumed request ID.

The positive case stages/confirms attach authority, attaches, issues fresh
diagnostics and mutation authority, executes Runtime.enable and Input.insertText
on the original page session, polls real retained broadcast events while filtering
a foreign session, refuses an unsupported lifecycle method before dispatch, and
detaches. All three durable ordered ledgers complete; the original child
connection and cached client pointer remain unchanged until detach. Fixture setup
errors were corrected without claiming a predecessor behavioral RED. Formatting
and production workspace Clippy pass; unrelated historical all-target test-lint
failures remain recorded separately.

The process retains at most 32 attachment records, including completed records;
reclaiming completed capacity is deferred under the critical-path priority rule.
No loaded runtime, browser or provider operation has been changed.
