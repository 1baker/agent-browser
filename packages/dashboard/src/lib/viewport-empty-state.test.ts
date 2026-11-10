import assert from "node:assert/strict";

import { viewportEmptyState } from "./viewport-empty-state.ts";

const engines = new Set(["chrome"]);
const base = { streamConnected: true, browserConnected: true, engine: "chrome", sessionName: "chatgpt-pro", screencastEngines: engines };

// Stream itself is down: say so, naming the session.
assert.deepEqual(viewportEmptyState({ ...base, streamConnected: false, browserConnected: false }), {
  title: `Not connected to session "chatgpt-pro"'s stream`,
  hint: "Check that the session's daemon is running, then reconnect.",
});

// Stream up, no CDP client: name the session and point at owner admission, not "browser gone".
const detached = viewportEmptyState({ ...base, browserConnected: false });
assert.equal(detached.title, `No browser attached to session "chatgpt-pro"`);
assert.match(detached.hint ?? "", /owner admission/);
assert.doesNotMatch(detached.title, /No browser connected/);

// No session selected yet.
assert.equal(viewportEmptyState({ ...base, browserConnected: false, sessionName: "" }).title, "No browser attached to this session");

// Existing connected states are unchanged.
assert.deepEqual(viewportEmptyState(base), { title: "Waiting for frames..." });
assert.deepEqual(viewportEmptyState({ ...base, engine: "lightpanda" }), { title: "Screencast not available for lightpanda" });

console.log("viewport-empty-state: 6 checks passed");
