# Massive Stocks Basic private peer v1

Work item [#485](https://github.com/1baker/work-tracker/issues/485). This offline Browser coordinator exercises the private contract adopted by [LastPass PR 20](https://github.com/1baker/authelia-agent-signin/pull/20) at merge `9e43094be5bfbb216a1cc7d7beb995575c780bcd`. Its module is test-gated. The tests use the frozen synthetic conversation from the [interface handoff](https://github.com/1baker/work-tracker/issues/485#issuecomment-7263160760) and fake owner ports.

## Original attempt

The owner adapter supplies the original attempt, exact Massive origin, profile, target, generation, deadline and local peer-instance binding. The real adapter must authenticate the peer and guard the original owner, executable, boot, target generation and finite deadline independently of frame fields. It must serialize the currentness check with each effect. The in-memory coordinator checks the boundary before and after operations. A durable original-attempt claim from the owner makes a second run ineligible, even after uncertainty.

The Browser first requires current public `https://massive.com/pricing?product=stocks` evidence, the verified policy bundle and eligibility. It checks the exact bound Stocks Basic offer at zero USD with no payment or conversion and no unresolved challenge. After a matching `PASSWORD_STAGED`, the Browser requires a new read-only capture of the same public offer for the original attempt. The owner records its SHA-256 and attests that this capture is current immediately before signup. Submit receives that exact digest and rejoins the recorded capture under the original owner guard. Absent, stale, mismatched or invalid evidence stops progression while retaining the staged password and original one-use claim. Verification-file pickup happens once if the original signup requires it. A live adapter would need to qualify protected, same-attempt pickup and completion. This code reads no verification file or link.

The authenticated post-signup account plan is a separate observation. Its plan fields must match the same attempt and free-tier requirements. The Browser passes an opaque short evidence reference for the store's independent verification. A syntactically valid reference and a staged registration do not certify the account. Only after the independent plan is available can the owner capture the key through the private port and send it to the fixed LastPass receiver. The owner must keep capture and private memory outside model-visible browser surfaces. LastPass independently verifies the evidence and publishes to its fixed protected destination. A matching, current `KEY_PUBLISHED` is the sole success.

## Frame and result

The version is `massive-stock-basic-private/v1`. The context SHA-256 covers the version and the ordered original attempt, origin, profile, target, generation and deadline, with each ASCII string prefixed by its big-endian 16-bit byte length. Each request has a 4-byte big-endian length, a 95-byte header with `MSB1`, kind, phase, status, three correlation sequences, context SHA-256 and peer binding, and a body of at most 65,536 bytes. `stagePassword` sends an opaque body. `publishKey` sends the length-prefixed evidence reference and private key bytes. Replies contain the exact request phase and correlation, with an empty body.

Only the original two writes are sequenced by the coordinator. The synthetic read-terminal parity check covers an empty read naming the original write, with no mutation. Production reconciliation would require its own same-scope, current owner evidence and must never replay the original write.

`HOLD` stops progression after a known refusal or missing requirement. Previously completed phases can remain durable. An ambiguous response or effect yields `UNKNOWN` and preserves the original claim. Results contain no secret, link, sink path or private reply body.

## Validation and delivery

Use provider-free fixtures and the repository's admitted Rust runner. Acceptance covers exact wire parity, staging before the sole submit, separate account evidence, one verification callback, and denied, stale, duplicate or uncertain operations with no further effects. Live peer construction, signed-in observation, protected filesystem access, durable sinks and runtime admission require separate implementation and exact qualification.
