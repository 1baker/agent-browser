import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const dashboard = readFileSync("packages/dashboard/src/components/compact-native-workspace.tsx", "utf8");
assert.match(dashboard, /<BakerSession>/, "The primary dashboard must expose the dedicated start action");

const { isBakerSessionAvailable, watchBakerSession } = await import("../packages/dashboard/src/lib/baker-session.ts");
assert.equal(isBakerSessionAvailable("https://example.org", undefined), false);
assert.equal(isBakerSessionAvailable("https://example.org", ""), false);
assert.equal(isBakerSessionAvailable("https://example.org", "https://example.internal"), false);
assert.equal(isBakerSessionAvailable("https://example.org", "https://example.org"), true);
assert.equal(isBakerSessionAvailable("http://example.org", "http://example.org"), false);

const root = "/api/baker/chromiumq/sessions";
const generation = "0123456789abcdef0123456789abcdef";
const calls: [string, string][] = [];
const updates: unknown[] = [];
const waits: number[] = [];
const start = new AbortController();
const fetchFixture: typeof fetch = async (url, init) => {
  calls.push([String(url), init?.method ?? "GET"]);
  if (calls.length === 1) {
    assert.equal(init?.body, undefined);
    return Response.json({ generation_id: generation, owner: "fixture" }, { status: 201 });
  }
  if (calls.length === 2) return Response.json({ generation, state: "ready", viewport: { width: 8, height: 6 },
    frame: { mime: "image/jpeg", data: "/9j/2Q==", captured_at_ms: 42 } });
  if (calls.length === 3) return new Response(null, { status: 502 });
  return new Response(null, { status: 404 });
};
await watchBakerSession(start.signal, update => updates.push(update), fetchFixture, async ms => { waits.push(ms); });
assert.deepEqual(calls, [
  [root, "POST"],
  [root + "/" + generation + "/view", "GET"],
  [root + "/" + generation + "/view", "GET"],
  [root + "/" + generation + "/view", "GET"],
]);
assert.deepEqual(waits, [1000, 2000]);
assert.deepEqual(updates, [
  { state: "creating" }, { state: "starting" }, { state: "ready", jpeg: "/9j/2Q==" },
  { state: "disconnected" }, { state: "ended" },
]);

calls.length = 0;
updates.length = 0;
await watchBakerSession(start.signal, update => updates.push(update), async (url, init) => {
  calls.push([String(url), init?.method ?? "GET"]);
  return new Response(null, { status: 403 });
}, async () => { assert.fail("Refused create must not retry or poll"); });
assert.deepEqual(calls, [[root, "POST"]]);
assert.deepEqual(updates, [{ state: "creating" }, { state: "unauthorized" }]);
