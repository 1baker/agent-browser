# Local owner projection: logical session names on Service browsers

Tracker: private work-tracker #81, segment `AB-LOCAL-OWNER-PROJECTION-20261109` (Option B).

## Contract

`GET /api/service/browsers` adds one response-only field to qualified tab handles:

```json
{ "sessionName": "<formal native session ID>", "leaseId": "<same formal ID>",
  "traceFilter": { "sessionId": "<same formal ID>" },
  "logicalSessionName": "<logical daemon name>" }
```

In plain English: each tab handle keeps its existing formal identity, and a handle that can be tied to exactly one live native session also says which logical daemon name that session uses.

- `sessionName`, `leaseId`, `ownerSessionId` and `traceFilter.sessionId` keep their formal meaning. Existing validators in lifecycle, diagnostics and desktop evidence are unchanged.
- The name comes only from the native `ManagedBrowserSession.name` in one read-only snapshot of the browser session store. It is never parsed from an ID, taken from caller JSON or Service State, or persisted.
- The field is added only when all of these agree: the handle is `valid` with no stale reason; the native session exists under that formal ID, is unexpired, has a valid name (`[A-Za-z0-9_-]`, at most 128 bytes) that no other live session uses and that is not another session's formal ID; its browser exists, is not idle closed, has a nonzero PID unique in the snapshot and the same profile as the session; the session is listed by exactly that browser; exactly one native tab has the handle's target, under the same session and browser; and the Service browser and handle carry the same browser ID, PID, profile and active session, with `leaseId`, `traceFilter.sessionId` and any `ownerSessionId` equal to the formal ID. The Service owner session under that formal ID must also be current: an active (not released or expired) lease, a deadline that has not passed (absent means none; unparseable refuses), ownership of this browser and the same profile. The check is read-only; it never runs lease expiry or changes Service State.
- Anything else omits the field. An absent or unreadable native store omits it everywhere, and the response then equals the previous one.
- The field is a factual projection. It does not make a handle valid, grant custody, a lease or task authority, or select a runtime lane by itself.

## Consumer pairing

The AuraCall consumer (Root's separate segment) selects handles by `logicalSessionName`, binds the native socket lane with it, and sends the formal handle fields back unchanged. The native backend independently checks the lane against the authenticated route and the formal `sessionName` against the native session ID.

## Source

- `cli/src/native/browser_navigation/managed_observation.rs`: pure join, response projector, read-only adapter and synthetic tests (prefix `local_owner_projection`).
- `cli/src/native/browser_navigation.rs`: module declaration only.
- `cli/src/native/stream/http.rs`: the `/api/service/browsers` arm only.

Predecessor reference: the Browser owner's uncommitted `managed_observation.rs` export (SHA256 `7238fdad…`) informed the snapshot uniqueness checks (one browser per session, PID and target uniqueness, idle closed exclusion). Its `capture`, `project` and navigate wiring are not reused; this module writes no Service State.
