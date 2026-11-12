# Retained build evidence on Service browsers

Tracker: private work-tracker #173 (parent #81). It builds on the local owner projection (`local-owner-projection-20261109.md`).

## Problem

AuraCall's retained access-plan join requires `browser.browserBuild` or `browser.browserBuildProof.browserBuild` to equal the selected build before it reattaches. `BrowserProcess` stores neither, and launch-time `browserBuildProof` is returned only to the launching caller. So `GET /api/service/browsers` could never satisfy the join, whatever Chrome was actually running.

## Contract

A browser row gains one response-only field when one of its tab handles passes the same qualified join that adds `logicalSessionName`:

```json
"browserBuildProof": { "applied": true, "state": "matched", "source": "live_process_executable",
  "browserBuild": "stock_chrome", "browserPid": 4242, "cdpEndpoint": "<row cdpEndpoint>",
  "profileId": "<row profileId>", "actualExecutablePath": "<live executable>" }
```

In plain English: when the service can tie a retained browser to its live native owner, it also says which build that browser is actually running. It reads the running process's executable and matches it against each build's executable.

- **Evidence origin:** the live process executable from the namespace-neutral process observer, as the launch-time proof uses. The comparison targets come from `browser_build_executable`, the same resolver the launch path uses (stock Chrome discovery and the ready Chromium Stealth manifest).
- **Never used:** profile build labels, the service default build, caller JSON or stored Service State fields.
- **Freshness:** the proof is computed per response and never persisted, so it can't go stale in storage.
- **The field is omitted when:**
  - there's no native snapshot or no qualified handle;
  - the row has no pid, `cdpEndpoint` or `profileId`;
  - the process is gone or unobservable;
  - the executable matches no build, or more than one;
  - a recorded `profile_executables` entry for the profile differs from the live executable;
  - the row's `bootEpoch` is present but isn't the current boot.
  Consumers then keep refusing.
- **Everything else is unchanged:** every stored field, formal handle, session and lease identifier, and `logicalSessionName` keep their meaning. The read launches nothing, reads no page content and writes nothing.
- **Residual limit:** native browsers have no recorded process start token. A pid reused by another process of the same binary, while the lease is current and the native tuple still agrees, would be reported with that binary's true build. Consumers attach through the row's CDP endpoint.
- **What it isn't:** the field is a factual projection. It grants no custody, lease, admission or task authority.

## Source

- `cli/src/native/browser_navigation/managed_observation.rs`: the `RetainedBuildEvidence` input, the live adapter, the projector and synthetic tests (prefix `retained_build_proof`).
- `cli/src/native/browser_session_host.rs`: the launch resolver was extracted to `browser_build_executable` without behaviour change, and `shared_browser_executable` is now crate-visible.
- `cli/src/native/stream/http.rs`: the `/api/service/browsers` arm only.
