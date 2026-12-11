# Browser stack runbook

chromiumQ is the Chromium build that runs the page. Agent Browser owns browser automation, profiles, and session continuity. Remote View owns the desktop and human viewer. The Sanitizer checks observation exports before they are shared. Sources: `chromiumq-operate/SKILL.md:8`, `docs/src/app/remote-view/page.mdx:3–10`, `docs/src/app/configuration/page.mdx:31–42`.

## See what is running

On Linux, run `agent-browser desktops` or `agent-browser desktops --json`. Both forms print the same JSON inventory. Check `warnings` first. An unavailable Service State, managed inventory, or retained display can leave ownership incomplete. A failed desktop inventory exits with an error. Sources: `cli/src/main.rs:2094–2117`, `cli/src/native/desktop_inventory.rs:587–603`.

| Section | Fields and how to read them |
| --- | --- |
| `desktops` | `pid` and `display` identify the desktop process and display. `kind` is `retained`, `disposable`, `service`, or `external`. `ownerSession` is the latest active managed session when known. `purpose` comes from its current tab's purpose or task name. `createdAt`, `lastActivityAtMs`, `ageSeconds`, and `rssBytes` show recorded creation, session activity, process age, and resident memory when available. Source: `cli/src/native/desktop_inventory.rs:604–641`. |
| `browsers` | `pid` and `display` identify the Chrome-family process and its display when known. `kind` is `retained`, `disposable`, `service`, or `unowned`. Use `ownerSession` to identify the recorded session. `orphan` flags a disposable without an active managed session. `createdAt` and `createdAtMs` show recorded launch or session creation, `lastViewerActivityAt` and `lastActivityAtMs` show viewer and session activity, and `ageSeconds` and `rssBytes` show process age and resident memory. Source: `cli/src/native/desktop_inventory.rs:644–714`. |

## Capacity, expiry, and RAM

- Admission caps disposable browsers at **2** and non-retained displays at **3**. The private-display check excludes the identified retained display and refuses an unavailable inventory. Sources: `crates/agent-browser-service-model/src/browser_session_manager.rs:14`, `cli/src/native/desktop_inventory.rs:20` and `cli/src/native/desktop_inventory.rs:446–459`.
- A disposable session becomes eligible for idle retirement after **30 minutes** since its last activity under the default policy. The reaper respects retained tab lifetimes and external protection. It also checks recorded disposable orphans against their exact launch and profile identity. Use `lastActivityAtMs` to check inactivity and treat `orphan` as a diagnostic. Sources: `crates/agent-browser-service-model/src/remote_view_tab_handoff.rs:23`, `crates/agent-browser-service-model/src/browser_session_manager.rs:2303–2316` and `crates/agent-browser-service-model/src/browser_session_manager.rs:2382–2403`, `cli/src/native/desktop_inventory.rs:154–181`.
- The RAM guard triggers when total observed Chrome-family RSS exceeds **8 GB** (8,000,000,000 bytes) or available host RAM falls below **15%**, using the defaults. It attempts to retire eligible idle disposables and records a pressure alert. To free RAM, use the inventory to identify disposable sessions you own, finish those tasks, close them through Agent Browser Helper with `browser_close` and their task IDs, and check the inventory again. Leave retained, external, and unowned processes with their owners. Sources: `cli/src/native/desktop_inventory.rs:730–746` and `cli/src/native/desktop_inventory.rs:783–850`, `README.md:78` and `README.md:7192–7199`.

## Share sanitized observations

The Sanitizer replaces configured protected values with `[publication site]`, `[host]`, `[email]`, and `[token]`. A screenshot returns `sanitize_inconclusive` when verification cannot finish, such as when OCR fails or times out, an expected replacement is missing, or low-confidence OCR resembles a protected value. It returns `sanitize_failed` when verification detects a protected value still present. Both results block image publication. Keep the image unshared and report the error code. Sources: `crates/agent-browser-sanitizer/sanitizer.json:3–25`, `crates/agent-browser-sanitizer/src/lib.rs:203–217` and `crates/agent-browser-sanitizer/src/lib.rs:261–355`, `docs/src/app/configuration/page.mdx:31–42`.

## Open the viewer and recover the session

Use the existing authenticated `handoffUrl` from Agent Browser. Its redacted form is `https://[host]/remote-view/<handoff-id>`. Require `operatorVisible.state=ready` before reporting the browser visible. Reopen the same link for reconnection. Baker handles Authelia sign-in. Sources: `docs/src/app/remote-view/page.mdx:3–24`, `docs/src/app/remote-view/page.mdx:229–242` and `docs/src/app/remote-view/page.mdx:310–321`, `chromiumq-operate/SKILL.md:15`.

Start recovery from the recorded session. Confirm the process executable is chromiumQ and get the display and Xauthority from the session's active Remote View slot assignment. Then use the symptom to focus the check:

| Symptom | Check |
| --- | --- |
| `verification_overdue` | Check StableTime health and Remote View's clock source. |
| `viewer_transport_identity` | Check the observed viewer peer and the deployed Remote View fork's mirrored-network handling. |
| `no_desktop_available` | Check for a slot assignment whose session is gone. Route an orphaned assignment to its owner for release and acknowledgement. |
| `native_browser_session_not_fresh` | Check the session journal. A new open requires a fresh session name. |
| Gateway Timeout after Authelia | Have the viewer owner check proxy-to-bridge reachability. |

Source: `chromiumq-operate/SKILL.md:10–15` and `chromiumq-operate/SKILL.md:34–40`.

## Which chromiumQ tab may I drive?

Drive only the page assigned to your task. Keep Iowa State work on the dedicated ISU tab, chat work on the tabs assigned to chat-cdp, and PM recon on its own assigned page. Each concurrent driving agent uses its own window. Let navigation settle before sending input. If you cannot establish ownership, pause and confirm the assignment. Sources: [Browser stack spec](https://github.com/1baker/work-tracker/issues/2043#issuecomment-7630582891) and [two-driver diagnosis](https://github.com/1baker/work-tracker/issues/2046).
