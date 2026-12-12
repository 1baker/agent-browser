import assert from "node:assert/strict";
import { currentHealth, overallHealth, runtimeHealthRow, nativeHealthRow } from "../packages/dashboard/src/lib/subsystem-health.ts";
const now = 100_000;
assert.equal(nativeHealthRow([{ slot: 1, state: "unavailable" }], now).state, "failed");
assert.equal(nativeHealthRow([{ slot: 1, state: "ready" }, { slot: 8, state: "unavailable" }], now).state, "attention");
assert.equal(nativeHealthRow([{ slot: 1, state: "ready" }], now).state, "healthy");
// Intentional stops can be identified only when the provider returns native health.
const stopped = nativeHealthRow([{ slot: 1, requestedState: "stopped", observedState: "absent" }], now);
assert.equal(stopped.state, "healthy");
assert.equal(stopped.detail, "0 ready · 1 stopped.");
const failedStart = nativeHealthRow([{ slot: 2, requestedState: "ready", observedState: "absent" }], now);
assert.equal(failedStart.state, "failed");
assert.match(failedStart.detail, /Desktop 2 failed to start/);
const failedVerification = nativeHealthRow([
  { slot: 1, requestedState: "stopped", observedState: "absent" },
  { slot: 3, requestedState: "ready", observedState: "unknown" },
], now);
assert.equal(failedVerification.state, "attention");
assert.match(failedVerification.detail, /Desktop 3 failed native verification/);
const legacy = nativeHealthRow([{ slot: 8, state: "unavailable" }, { slot: 2, state: "ready" }, { slot: 3, state: "unavailable" }], now);
assert.equal(legacy.detail, "1 of 3 desktops pass Native readiness. Unavailable: 3, 8. They may be stopped or failing verification. This check does not prove an authenticated display connection.");
assert.equal(legacy.state, "attention");
assert.deepEqual(nativeHealthRow([{ slot: 1, state: "ready", observedState: "absent" }], now),
  nativeHealthRow([{ slot: 1, state: "ready" }], now));
for (const invalid of [[], {}, null, [{ slot: 1 }]]) assert.equal(nativeHealthRow(invalid, now).state, "unknown");
assert.equal(runtimeHealthRow({ ready: true, state: "ready" }, now).state, "unknown", "a ready flag without dated evidence is not health");
assert.equal(runtimeHealthRow({ ready: true, state: "ready", observedAtEpochMs: now - 30_000 }, now).state, "unknown");
assert.equal(runtimeHealthRow({ ready: true, state: "ready", observedAtEpochMs: now + 10_000 }, now).state, "unknown");
const degraded = runtimeHealthRow({ ready: false, state: "degraded", observedAtEpochMs: now, issues: [{ code: "native_verification_missing" }, { code: "https://private.invalid/path" }] }, now);
assert.match(degraded.detail, /native_verification_missing/);
assert.doesNotMatch(degraded.detail, /private.invalid/);
const ready = runtimeHealthRow({ ready: true, state: "ready", observedAtEpochMs: now }, now);
assert.equal(ready.state, "healthy");
assert.equal(currentHealth(ready, now + 30_000).state, "unknown");
assert.equal(overallHealth([ready, { ...ready, state: "unknown" }]), "unknown");
assert.equal(overallHealth([ready, { ...ready, state: "attention" }]), "attention");
assert.equal(overallHealth([ready, { ...ready, state: "failed" }]), "failed");
assert.equal(overallHealth([]), "unknown");
console.log("Subsystem health evidence checks passed");
