---
name: agent-browser
description: Browser task workflows through Agent Browser MCP, with CLI fallback. Use for website navigation, forms, login, extraction, screenshots, testing and browser automation.
allowed-tools: Bash(agent-browser:*)
---

# Browser Automation with agent-browser

Token-protected native control uses `AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE`, an absolute private owner-only regular file. Read [Remote View setup](references/cli-and-service.md) before configuring native control.

For post-cutover inspection of a generation-managed workstation, run
`agent-browser install doctor --json` and read `data.workstationCutover.ready`.
It checks the selected generation, stable unit links, loopback dashboard HTTP
200 and the selected ingress backend manifest. The exit code reports overall
install-doctor health.

For a Guacamole route that cannot reach local XRDP, check
`rdp_backend_port_matches_xrdp` in `agent-browser doctor remote-view --json`.
The check shows both ports for each mismatched managed local connection.
From a checkout, `pnpm sync:rdp-guac-route-specific-user-pool -- --repair-port`
previews a JSON diff. With explicit repair authorization, add `--apply` to
update only the port parameter for managed root-level connections to
`host.docker.internal`. An empty diff means the ports are already aligned.

For an existing operator chromiumQ instance with approved loopback CDP access,
`agent-browser remote-view open-viewers --cdp http://127.0.0.1:9333` opens or
refocuses the public Guacamole viewers for ready routes. Report
`needs_human_signin: authelia` to the operator and leave the sign-in form
untouched. Use the returned tab IDs to identify the viewers.
The host must have `AGENT_BROWSER_AUTHELIA_HOST` set to the HTTPS sign-in
hostname, such as `example.org`.

For a registered ChromiumQ session, `agent-browser --session <name> window new <url>`
opens a separate window in the attached browser's default context and returns
the new target ID. The command requires an existing attached worker.

## Observation exports

The JSON `data` object for `screenshot`, `get text`, and `snapshot` includes
`human_needed` and `human_needed_reason`. A needed handoff reports `true` and
`"challenge"`. A clear result reports `false` and `null`. If the `get text` or
`snapshot` check fails, the command still succeeds with `null` and
`"check_unavailable"`.
Detection includes visible widgets in open shadow roots and visible same-origin frames.
When `human_needed` is `true`, stop automation and hand off to the operator.
An empty snapshot reports `false` and `null`.

Browser observation exports automatically redact email addresses, tokens, phone
numbers, and Luhn-valid card numbers on every site. To add rules or change the
OCR confidence threshold, copy the shipped `sanitizer.json` to `~/.agent-browser/sanitizer.json`
(or to the directory set by `AGENT_BROWSER_HOME`). The screenshot check uses local
Tesseract and English language data. The default confidence threshold is 80.
The threshold applies to OCR words that closely resemble a protected original.
An image with no recognized words passes the OCR check.

The optional `sets` array groups personal rules by name. Only `snapshot` can
skip an enabled set, when stable reads of the top-level URL and title establish
a scope mismatch. On page drift or an unavailable read, and for all other
observations, apply every enabled set. Baseline and top-level rules always
apply. Add `sets` only after all binaries sharing the config support it and
remove it before rollback.

During screenshot capture, the sanitizer masks media, cross-origin frames, and
form fields that match redaction rules. It suppresses CSS images and generated
content, then restores the page after capture. The image still goes through OCR.
A screenshot that cannot be sanitized or verified returns `sanitize_failed` or
`sanitize_inconclusive` without publishing an image.
The JSON failure can include `failure.sanitizerReason` with the stage and any
matched placeholder. The Sanitizer dashboard shows the same redacted detail.
On Unix, screenshot detector request diagnostics are written to
`~/.local/state/agent-browser/sanitizer-detector.log` with mode `0600`.
The records include phase, input lengths, latency, response class and span
count. They contain no page text or site identifiers.

Set `AGENT_BROWSER_DETECTOR_URL` in the runtime host environment to enable
site-specific detection. The endpoint must use the literal loopback host
`127.0.0.1` or `[::1]`. The host sends text after rule redaction and masks
detected spans with `[pending]`. If detection, masking, or suggestion storage
fails, the host refuses the observation. Leave the variable unset to use the
existing rules alone. The Sanitizer dashboard shows suggestion metadata.
Page PDFs are unavailable while sanitizing until the Sanitizer can verify them.

Use `agent-browser sanitize audit [--rules <file>] [--json] <path>...` to
scan local UTF-8 files or directories without changing them. Findings contain
a path, one-based line and column, rule label, and character length. JSON Lines
findings go to stdout, with skipped inputs and per-rule counts on stderr.
Exit status is 0 for clean inputs, 1 for findings, and 2 for an error. Use
`--rules` to override the installed rule file for this run.


The managed browser’s CDP indicator reports the recorded loopback port when available. Treat it as display information, not permission or readiness to connect.

## Handoff creator context

For native chromiumQ on pool `ab01-dev`, use `remote-view open` with
`--browser-build stealthcdp_chromium` and a fresh `--session-name`. This form
uses a disposable task profile and the desktop acquired for that request.
Use `--dry-run` to read the verified build, pool and session plan. The desktop
assignment stays pending and any existing session stays untouched. For launch
success, check the actual executable, exact browser/session/tab/target,
`presentationState: native_desktop`, ready `operatorVisible`, and the
desktop and window evidence. Relay the opaque handoff URL.

For tasks you create, supply `serviceName`, `agentName` and a concrete `taskName` on `browser_open`. For example, a Codex task can use serviceName `codex`, agentName `Codex`, and taskName `Launch QBO browser`. The CLI equivalents are `--service-name`, `--agent-name` and `--task-name`; for `remote-view open` creation, also supply `--origin-kind agent`. Missing or blank labels are rejected before task creation. MCP records origin `agent` without a caller field. For service requests, pass originKind in params; an authenticated or local principal is not a substitute for the creator labels. Do not fill `humanName` from the person requesting automation. Descriptive labels are not authenticated identities.

Creation context is retained once. Later polling or Share does not replace it. Cards fall back to profile/session context and omit missing identity fields, rather than inventing an owner. A job ID alone does not provide useful creator attribution.

Workspace health distinguishes intentionally stopped desktops once Remote View provides native health. Legacy providers report ready and unavailable desktops.

## MCP task workflow

For an explicitly selected owner-controlled bootstrap, service action `url` with
`params.retainedCacheOnly=true` can prepare the existing logical lane's original
worker cache using its current formal `serviceTabHandle`. It verifies native
child policy and the recorded live endpoint without launch, recovery, tab
acquisition, focus or navigation. It supplies no owner-transfer or registered
identity authority. Preserve any failed/unknown preparation hold; do not retry it
through an ordinary `url` or another lane.

Use `browser_open` with `{ "profile": "editorial", "profileMode": "persistent", "taskKey": "editing", "url": "https://example.com" }`. It creates or reuses the profile and returns `data.taskId`, `profileId`, `browserId`, `tabId`, and `url` in the MCP text payload. Pass `taskId` to subsequent page actions. Replay the same `taskKey` to return its current page and preserve edits without navigating again; use distinct keys for independent tasks. End only your task with `browser_close({ "taskId": "<returned-task-id>" })`.

Use `profileMode: "existing"` to require an existing profile. Use `profileMode: "disposable"` without `profile` for temporary work. Profile creation, session selection, replay, and scoped closure happen inside the workflow operation.

For human assistance, call `browser_handoff({ "taskId": "<returned-task-id>" })` and give the person its complete `data.handoffUrl`. Require `operatorVisible.state=ready`. Continue page actions with the same task ID afterward. If `remote_view_public_origin_missing` is returned, report the server configuration guidance; the operator configures `AGENT_BROWSER_PUBLIC_ORIGIN` for the Agent Browser service. Task callers do not assemble provider URLs.

The handoff URL resolves the current owned desktop and redirects to native Remote View authentication without a Dashboard login. The public locator remains read-only. A valid link whose target expired continues through native authentication to browser-owner recovery when the private gateway callback is configured. Keep the same opaque URL; missing callback configuration reports unavailability. Human use requires native display confirmation. Reuse the opaque URL.

An operator can open an existing HTTPS Remote View link on another device with
the standalone `chromiumQ` client launcher and `CHROMIUMQ_VIEW_URL`. The
operator completes Authelia sign-in in that window.

When the person finishes, call `browser_continue({ "taskId": "<same-task-id>" })` to read the current task identity and URL, then continue page actions. This preserves the current page and edits; it is separate from CLI executable-transfer handoff.

On Linux, the MCP stdio server routes an implicitly default `service_browser_capability_preflight` call to the existing `dashboard-service-backend` worker when using per-session sockets, the default socket is absent and the worker can be uniquely qualified. Explicit sessions and selected shared runtime hosts keep their existing routes. A busy or unqualified fallback refuses before dispatch. Preflight starts neither a daemon nor a browser, and the result names the session that answered.

The default MCP catalog contains 12 workflow tools: `browser_open`, `browser_navigate`,
`browser_snapshot`, `browser_click`, `browser_fill`, `browser_screenshot`, `browser_tab`,
`browser_handoff`, `browser_continue`, `browser_close`, `browser_command` and `browser_discover`.
Page actions require `taskId`. Use `browser_tab` to list, create, select or close this
task's tabs; repeat a stable `tabKey` when retrying creation. Creating a tab after
an owner restart reconnects to the verified live browser and preserves existing
tabs. Peer tabs stay outside this scope. Use `browser_discover` for one advanced operation's argument schema,
then `browser_command` with `taskId`, `action` and page arguments in `params`.
Close rejects a changed selection.

For downloads, use `action: "download"` with the link selector and destination
path in `params`. Existing-profile tasks use the current browser; clients do not
establish ownership or repair stale internal records before downloading.
Ordinary continuation reconciles interrupted publication using the current live
profile browser, preserving the task and authenticated state.
For default Linux DEV generation replacement with a retained browser, the
operator-only `scripts/development-runtime.js transition` holds native admission
closed through exact old-host retirement and stopped-unit publication. Inspect
the original transaction after uncertainty. Finish starts the qualified passive
host, verifies the same successor through ingress publication and preserves the
original drain as release evidence. Owner admission follows separately.
Strict mode still requires the installed legacy-writer holder. An explicitly
selected private request may use `retirementMode: "graceful-exit"`, with nonempty
`continuity.targetIds` and `continuity.historyFiles` path/SHA-256 selectors.
This permits shutdown work before normal host exit; it promises no pre-exit
writer exclusion. The original Chrome/profile, live selected target identities
and URL digests, and private history bytes must remain unchanged. The operator
must qualify coverage of all relevant once/carry/UNKNOWN histories separately.
History files must be owner-private or single-link, user-owned files directly
inside a verified user-owned private directory. Unchanged atomic persistence
may replace a file during shutdown; original path, contents and parent identity
stay bound, and the latest file identity is rechecked during ingress commit.
Do not select mutable observations or SQLite WAL files as immutable ledgers.
Each selected file's fixed `-wal` sibling must be absent or an empty qualified
regular file at observation and final commit; pending or unqualified WAL refuses.
Missing evidence or changed state holds the same transaction without replay.
Do not call these commands as a substitute for ordinary task continuation.
A new ordinary task command refreshes stale clean session state before acting;
unpublished effects remain held for reconciliation without command replay.

### Guarded forward adoption

For an operator-approved recovery of an exact `operator_recovery_required`
transaction with `forward_completion_required` and `committed_no_change`,
use `install candidate stage` from the absolute reviewed production candidate
executable with its sealed build documents. Staging returns `generationId`.
Use that value as `--new-candidate-generation` on `install transactions
adopt-forward`, with the transaction ID, revision, current candidate and
census digest from inspect. The action preserves the drain owner and committed
effects through reconciliation. Confirm acceptance and drain release using
inspect. After an interruption use exact guarded resume from fresh inspect
values. Source or fixture success grants no authority to run this procedure.

For an interrupted supervisor takeover where both recorded hosts have exited,
run the reviewed controller's guarded `install transactions resume
--exited-cold-recovery --qualify-only` command. If an unrecorded host or any
listener remains, stop for the approved operator packet. Use the same guards
for the authorized apply after a passing preflight. Confirm a unit-owned host,
an accepted transaction, and released admission before restoring the dashboard.

On Linux, a committed upgrade stopped by `post_commit_reconciliation_failed` can use
`agent-browser install transactions reconcile-forward --help` for the guarded
recovery command. The default dry run reports a recovery digest and the
dashboard path, `shadow` or `managed_stage`, while leaving admission closed.
Apply requires the same ledger and process pins and
`--apply --expect-recovery-digest` with that digest. After rebinding the lane
supervisor, the command promotes the verified shadow or stages and promotes
the selected generation's managed dashboard backend if no shadow is recorded.
A staging failure, verification failure, or ingress conflict leaves admission
closed. The runtime host and protected Chromium process keep running.

For the exact two-host committed forward-adoption recovery, use a reviewed standalone controller with the guarded `install transactions resume --forward-host-recovery <absolute-reviewed-request.json>` path and the operator packet. Stop on a process, selector, unit or ingress mismatch, or an uncertain effect. Obtain operator approval for the exact live sequence. Run the same command with `--qualify-only` first and require a passing JSON preflight before seeking approval for recovery.

For a native Remote View workstation pass `--remote-view-settings <file>` when
staging the reviewed candidate or applying a workstation install. Use the native
loopback control origin and pool with the optional application, desktop count,
absolute control token file path, and `AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN`
for the reviewed external HTTPS viewer. Staging binds the settings to the
generation. Unit start, cold bootstrap, and replacement resolve the viewer
origin from the executing generation. An explicit process value takes
precedence. With no origin configured, the runtime returns
`remote_view_public_origin_missing`. For forward recovery adopt the returned new
generation, and resume using the sealed settings after an interruption. A
conflicting native control value blocks convergence with
`remote_view_settings_conflict`.



For an approved cold forward recovery, stage a reviewed build containing
`recover-cold-host` and select it with guarded `adopt-forward`. If the transaction
stops at `operator_recovery_required` with `forward_completion_required`, inspect
for the current guards and invoke
`install transactions recover-cold-host --transaction-id ID --expected-revision N --candidate-generation GENERATION --census-digest DIGEST --json`
from the reviewed controller. The command acts on the sealed selected payload,
requires a transaction with no recorded old host or transfer lanes, and checks
the listener census and retained process identity before bootstrapping. A retry
can reuse only the exact host already recorded by the command.
### Read-only reconcile preflight

On Linux, use the captured transaction revision, route profile, and session to
inspect the cold local launch scenario for an install transaction that requires
operator recovery.

```bash
agent-browser install transactions preflight --transaction <upgrade-uuid> --expected-revision <n> --route-profile <name> --session <name> --scenario cold-local --json
```

In plain English: the command reports the private epoch checks in the order
they would run for a cold local launch. It acquires no locks, connects to no
sockets, creates no files, and performs no recovery actions.

The checks are a sequence of observations. A refusal after a simulated
creation or lock acquisition is conditional. The report cannot establish
lock contention at the time of the historical failure. Host environment and
child-process evidence can support the selected scenario. A warm daemon can
take a scoped dispatch or CDP reuse branch outside this diagnostic's scope.
Candidate-source linkage relies on the retry-6 build record.

On Linux, use `agent-browser --session <name> adopt` to recover a registered
chromiumQ session after its daemon exits. The command verifies the browser PID
and start time, installed build digest, profile directory, and recorded local
DevTools endpoint before attaching. It refuses missing or conflicting evidence.
A successful adoption preserves the browser process and profile lease. Resume
the same session with `agent-browser --session <name> --no-launch eval '1+1'`.

If stale transport recommends `handoff prepare` but returns `prepared=false`
and `browserPresent=false`, there is no candidate to attach. On Linux, inspect
`agent-browser install workstation --dry-run --runtime-replacement-policy preserve --json`
and follow its plan before retrying. Keep profiles, peers and unresolved effect
custody intact; this read-only plan does not authorize a reset or host restart.
Read `browsersEndingWithHost` for the predicted closures of owned browsers
during a cooperative upgrade that moves the host under supervision. Check
`browsersWithoutOwner` for browsers predicted to be kept or with unknown
outcomes. If the report is `incomplete`, review its gaps and account for
browsers that may be missing from the list.

Retirement permits diagnostic reads but fences handoff writes. On lock timeout,
run `agent-browser service jobs --json`, then refresh the access plan. Reconcile
uncertain effects before retrying; never terminate the holder or reset a profile.

Selection and Share wait their turn on the same native desktop.

Diagnostic discovery identifies `service_browser_capability_preflight` as a standalone no-launch MCP tool. Other diagnostic and administrative entries point to their supported CLI or API operations.
Retired lease, recovery, repair and reset MCP tools are unavailable, including
through advanced dispatch. There is no legacy catalog mode.

Return, store, and reopen only `handoffUrl` at `/remote-view/<handoff-id>`. Never send providerExternalUrl.

## Operator workspace

Read [Operator workspace](references/cli-and-service.md#operator-workspace) before dashboard tab selection, sharing, handoff-policy editing or investigating rail freshness. Remote View owns the viewer and its existing authentication.

## Sharing a profile between tasks

Use a separate task/session and tab for each workflow. Shared profiles share login and persistent site state. Read [Sharing a profile between tasks](references/cli-and-service.md#sharing-a-profile-between-tasks) before coordinating shared-profile work, foreground input or closing a peer task.

## CLI fallback

Use `agent-browser --version --json` to identify the binary under inspection. It reports `version`, `sourceRevision`, `sourceBranch`, and `dirty`. Missing Git provenance is reported as `"unknown"`.

Use the no-launch service status to check browser build manifests. Only a
ready manifest supplies an executable. For `chromiumQ.artifact.v1`, the
executable and smoke files must resolve inside the artifact directory and
match the manifest's SHA-256 digests.

If `browser_open` is absent from the client's callable tools, report missing
Agent Browser MCP integration. Register the installed `agent-browser mcp serve`
stdio command in that client and reconnect to refresh its cached catalog. Use
the installed CLI to continue the task while integration is corrected; server
`tools/list` alone does not prove client exposure.

For harness chats that need disposable headless browser tasks, register
`agent-browser mcp serve-restricted`. Use the returned task ID with
`browser_navigate`, `browser_snapshot`, `browser_click`, `browser_fill`,
`browser_screenshot`, `browser_tab` and `browser_close`. Screenshots arrive
as sanitized PNG image content. A local test page requires its exact
HTTP(S) origin in the server's startup arguments.

Command help, including `service --help` and `service -h`, runs locally without browser launch or Service State writes. Unknown command help returns a typed error. `runtime create --help` describes profiles; creation returns `created` and `userDataDir`. MCP payloads use `success`, `data`, `error`; CLI failures add `type`.

Inspect `agent-browser.runtime-health.v1` for proactive runtime drift and
bounded recourse. Read the advanced reference's runtime custody diagnostics
before maintenance, retirement reconciliation or interpreting unknown effects.
Compact logs; scrub exported URLs.


Use the installed `agent-browser` executable when MCP is unavailable. Read
`agent-browser <command> --help` for the requested operation. Choose the task's
profile and named session explicitly; preserve peers and stored authentication.
Do not run setup, process cleanup or profile resets just to open a browser task.

A normal CLI sequence is:

```bash
agent-browser --runtime-profile editorial --session editing open https://example.com
agent-browser --session editing snapshot -i
agent-browser --session editing fill @e1 "Draft text"
agent-browser --session editing click @e2
```

A managed `tab list` can report `data.selectedTarget: "stale"` alongside the
tracked tabs still present. The selection stays unresolved. The first
`tab new` after a CLI-owned launch can reuse an untitled `about:blank` startup
tab with the same target ID.

Run `tab list --json` in the same managed session to see the indexes and target IDs.
`tab close <n>` checks that the index still identifies the target from the last list.
Use `tab close --target <targetId>` to select a target by ID.
An explicit index or target ID closes exactly the selected target or refuses.
A successful tab close prints `Tab closed` with the URL host when available.
If a managed creation remains pending, use
`agent-browser --session <name> --json tab reconcile`. An adopted target reports
`navigation: "unverified"`; navigate explicitly if needed. Legacy abandonment
requires the exact command digest. Use `tab reconcile --abandon-unbound <request-id>`
for an expired request without a session and browser binding. Both explicit
actions record abandonment without operating tabs.

If `tab new` reports `chromiumq_attachment_unresolved` after the last task tab
closes, run `chromiumQ --json` and pass its `sessionName` to
`agent-browser --session`.

For an existing daemon and healthy browser, use `--session <name> --no-launch`
for tab listing or admitted page actions. Supply `--tab <target-id>` before
the page command to select an already attached tab. A guarded batch checks all
steps before page effects. The same subject may reconnect an already-disconnected
tab admission. A tab held by another live connection, a missing target, or any
operation requiring launch, recovery, or profile lease changes is refused.

### Press and hold

On an owned game page or local fixture, use
`agent-browser hold "#charge" --ms 1500 --json`. A selector, element reference,
or viewport point such as `240,180` is accepted. Supply a duration from 100 to
10000 milliseconds. The left mouse button is used by default and can be
specified with `--button left`. Read `held_ms` in the result for actual timing.

### Release a target's device metrics override

Use `agent-browser set viewport-release <target-id>` in the runtime session
that already owns the target's CDP attachment. The service request action is
`viewport_release` with the exact `targetId`. Acknowledgement confirms that
Chrome accepted the clear. Verify the resulting dimensions separately.

## Private browser activity holds

If a command returns `private_epoch_held` or a viewer withholds protected data,
stop and route the sanitized refusal to the browser owner. Preserve the current
profile and attempt. The owner's task authority directory must stay bound to the
same protected store across processes. Do not edit or clear it.

## SiteGuide routines

Discover `category:"playbooks"` and use `browser_command` in the existing task. Before login, hosted-helper use, guide development or bounded collection, read [SiteGuide routines](references/cli-and-service.md#siteguide-routines) and [the routine guide](references/playbooks.md). Verify the intended account/company; browser login and OAuth/API readiness are separate.

## Read more only when needed

Retained-task recovery rechecks interrupted launch custody in the running host.
It requires proven process and profile absence, preserves launch history, and
leaves other profiles' claims unchanged. Continue through the original taskId.

A current RAM alert refuses new disposable profiles with `ram_pressure` and leaves retained and service browsers unaffected.
New-process memory pressure uses eligible owner cleanup and a bounded wait;
continue existing tasks through their taskId. Completed session/tab history is
bounded in active memory and retained durably. Use `agent-browser runtime history
sessions 100 --json` or `runtime history tabs 100 --json` for bounded archive pages;
pass `data.nextCursor` as the next positional cursor. Handoff target evidence
remains available. Read the advanced reference for host resource settings.

- [Commands](references/commands.md): detailed CLI syntax.
- [Snapshot references](references/snapshot-refs.md): find and use element refs.
- [Authentication](references/authentication.md): requested login and state reuse.
- [Session management](references/session-management.md): named CLI sessions.
- [Advanced CLI and service reference](references/cli-and-service.md): flags,
  installation, API contracts, diagnostics and explicit maintenance.

Use `browser_discover` for advanced MCP metadata.


### Baker chromiumQ dashboard view

On the protected Agent Browser dashboard, **Start Baker session** uses the
dedicated viewer proxy to authorize the start request.
After a successful start, the dashboard polls the returned chromiumQ
generation for a read-only view. A refused start shows an authorization
message and makes no view requests.

### Dashboard summary diagnostics

The Sanitizer page at `/sanitizer` reports rule totals and the last
50 blocked outputs from this Agent Browser runtime host. Counts cover command
output, page HTML, screenshots, snapshot text, screenshot labels, and
diagnostics. Totals reset on host restart or when a counted invocation loads changed
configuration. The page shows placeholders, pattern counts, rule scope, and
refusal categories and timestamps.

On the loopback dashboard, a superuser can approve or reject a suggestion. The
page shows suggestion metadata and keeps the value on the runtime host. Approval
adds a case-insensitive literal rule for all sites. The next observation uses
the updated configuration and resets the redaction totals when it loads the
change. Rejection suppresses the same suggestion on that site while its ID is
among the 500 most recent rejections.

For subsystem health, workspace inventory or embedded-viewer failures, read [Dashboard summary diagnostics](references/cli-and-service.md#dashboard-summary-diagnostics). A prepared handoff or reachable service alone does not prove a connected Native display. For a failed embedded page, read [failure guidance](references/cli-and-service.md#embedded-native-desktop-failure-guidance) before retrying.


## Explicit preparation before owner admission

`agent-browser-dev --session existing-owner --json service owner-admission prepare /private/prepare-request.json`

Use a matching reviewed CLI/runtime-host generation within an owner-qualified
operation. An older host is not a preparation endpoint.

This private command is explicitly effectful. It requires an existing authenticated
runtime host and matching native/formal owner records. Its closed
`agent-browser.retained-owner-prepare-request.v1` contains `scope` (the strict
retained-manager scope request) and required boolean `constructSharedHost`.
The file must be owner-only, single-link, no-follow and at most 64 KiB.
Scope actions/origins describe context, not permission. Do not supply an expiry,
admission ID, lifetime, script or allow flag. An expected browser-worker generation
is refused because this path does not qualify that actor.

The actual native CLI policy/confirmation/domain inputs are preserved. The exact
original session/profile config commits through the existing guarded constructor,
with no local-launch profile and reconciliation/monitoring disabled. Conflicting
or uncommitted lanes refuse. Construction may start a control worker and local
stream listener and write stream metadata. It never starts a daemon, retries,
attaches a browser, prepares a retained cache, observes a URL, consumes a Native
once or issues admission.

When `constructSharedHost` is true, an absent shared host may initialize/migrate
store/catalog metadata and start its runtime thread. That separate construction
is not metadata-only. When false, absence stays absent. A present host returns
its Source-generated instance identity and actual stored `sessionIdleTimeoutMs`,
bound to the runtime-host process, lane generation and config fingerprint. It is
not a default inferred by the caller or a requested lifetime. A runtime thread is
not a qualified retained browser worker. Policy-allow, browser currentness,
aggregate allowance and admission remain unqualified.

The result reports its stage and possible partial construction effects. A later
error or lost response does not undo earlier work: do not automatically retry,
reset once records, replace another lane or claim rollback. The existing
`effect-policy` inspection remains non-constructing; preparation does not select
another policy query or any provider submission. See
`docs/dev/retained-owner-prepare-20261114.md` for the Source contract.

## Explicit admission of a retained native owner

Use the existing native owner when its browser is running but has no service-owned tab binding. After installing a matching reviewed DEV candidate, the owner can explicitly admit that exact process, profile, session and tab:

```bash
agent-browser-dev --session existing-owner --json service owner-admission admit /private/owner-request.json
agent-browser-dev --json service owner-admission inspect original-admission-id
```

In plain English: the first command creates a finite, policy-checked service binding for the browser already owned by Agent Browser. It does not start a daemon, launch a browser, create a tab, select a page, enter text or grant permission to Send. The second command reads the original saved result after a lost response; it does not retry or renew the operation.

The request is an owner-only regular file with mode `0600`. Its closed schema is `agent-browser.retained-owner-admission-request.v1`. Supply `admissionId`, the original `sessionName`, `sessionId`, `browserId`, `profileId`, `tabId`, `targetId`, the verified `expectedPid`, `expectedStartToken` and `expectedExecutableSha256`, absolute `expiresAtMs`, positive `minimumRemainingMs`, and the exact `serviceName`, `agentName` and `taskName` of the receiving child. These values select facts to check; JSON validity or assurance labels cannot create authority. No credentials belong in the request.

The managed host verifies the original profile/process and reads the exact target URL through its existing worker without focus, navigation or task-marker cleanup. `profileId` resolves to its named catalog entry or to the native disposable allocation recorded for the same `sessionName`; the same ID in both sources, another lane's allocation, or another profile aliasing its path refuses, and nothing is registered or copied. Current profile policy must permit local observation and control of the admitted child. Restricted/exclusive policies and conflicting owners refuse. Every subsequent child call must use the same service, agent and task labels; task-name changes are not equivalent subjects.

The requested remaining lifetime and minimum whole-call horizon must fit the actual configured native owner lifetime. Its default is five minutes; a larger SDK watchdog does not extend it. This command does not change configuration, borrow previous rights or reset task/once/UNKNOWN history. An uncertain or consumed admission is readback-only, including when a different admission ID selects the same original resource. Historical readback is not fresh authority; revalidate actual handles before use.

Retained profile verification keeps the public `browser_session_profile_process_identity_unavailable` error. Private diagnostic logs add a closed observation kind without paths, arguments or FD targets. On Linux, only a classified permission obstruction may use the bounded same-executable user-manager observer; it must prove the same PID/start/executable, UID and caller-anchored canonical profile directory. An unavailable root anchor, changed identity, partial observation or wrong profile still refuses. Admission also requires its supplied executable SHA256: the same observation context hashes the selected kernel executable, checks its image identity and process/profile currentness before and after, and returns no observed digest or bytes. Image verification accepts at most 640 MiB using a fixed 64 KiB buffer within the unchanged helper deadline; oversized, unavailable or partial reads refuse. This read-only observation does not launch a browser, renew a lease or authorize retry/Send.


The private owner can inspect current action, confirmation and domain policy with `agent-browser --session existing-owner --json service owner-admission effect-policy /private/policy-request.json`. The closed `agent-browser.retained-manager-effect-policy-request.v1` request selects exact native/formal session, browser, profile, tab, target and service/agent/task labels, bounded `actions` and HTTP(S) `origins`, with optional expected lane/worker generations. It is an owner-only regular file (maximum 64 KiB); no script, expiry, capability or allowance is accepted. Only an already-committed lane, loaded native host, published formal subject and existing browser worker can answer. Missing, changed or unreadable state refuses without startup, attach, activity/lease renewal or once consumption.

Both actual policy layers are returned separately with scoped decisions, fingerprints and generation values; caller flags cannot substitute for either. A separate confirmation requirement or blocked origin is not an allow. The result grants no admission, browser/account currentness, aggregate effect allowance or Send authority. Ordinary per-use guards remain authoritative. See `docs/dev/native-manager-effect-policy-20261113.md` for the bounded contract and its limitations.

For an expired **completed** admission only, the operator may explicitly select one continuation with `service owner-admission continue <private-request.json>` on the same exact `--session`. Use the closed `agent-browser.retained-owner-admission-continuation-request.v1` schema: retain the original subject/resource/process fields, choose a distinct `admissionId` and fresh finite `expiresAtMs`/`minimumRemainingMs`, and add `originalAdmissionId` plus `originalTerminalSha256` (the `terminalSha256` returned by original `inspect`, hashing the original terminal file bytes). This is not a general renewal or permission to retry an uncertain admission. The original pending record, completed receipt and resource-once file remain immutable. One separate continuation intent is consumed before effects; failure or uncertainty cannot refund it, and a different ID cannot obtain another continuation. The result uses `agent-browser.retained-owner-admission-continuation-result.v1`, links the original ID/digest, and is inspected by the same historical `inspect` command.

After one expired **COMPLETED continuation**, the local owner may explicitly select one `service owner-admission successor <private-request.json>` on the same exact `--session`. The closed `agent-browser.retained-owner-admission-successor-request.v1` retains the continuation's 18 fields and original-root links, and adds `successor: { parentAdmissionId, parentTerminalSha256, nextUseId }`. The parent must be that completed continuation with its exact terminal digest and consumed continuation marker. The private owner invocation and current policy remain mandatory; `nextUseId` binds one receiving use for audit, and cannot assert approval, assurance or Send authority. Physical identity, unchanged native/Service parent lease, target, subject and current permission bounds are revalidated. A fixed same-resource successor-once record is consumed before effects, independent of request/use IDs. No recursive successors, automatic renewal or refund are supported. The new `agent-browser.retained-owner-admission-successor-result.v1` preserves the original links and adds `parentAdmissionId`, `parentTerminalSha256` and `nextUseId`; strict receivers must explicitly support this new 11-field result. Native and Service finite deadlines advance together through the existing durable operation; partial publication stays consumed/inspect-only. All original and continuation claims/terminals and caller UNKNOWN history remain unchanged. Application retries, receiver arming and Send require their separate actual authorization.

Continuation rechecks the same physical owner/target, exact published records and current profile policy without broader permissions or stronger assurance. It advances only the selected native finite expiry/activity bookkeeping and the expired ServiceState lease to the same deadline within the existing finite policy. IDs, profile, conversation/history, unrelated native fields and all original receipts remain unchanged. Native persistence and currentness checks precede service publication; failed or partial publication stays consumed and inspect-only, never COMPLETED. The broker still rejects expired native and service leases. Root's unused original request and an already-waiting receiver remain external operational release gates; this native operation does not prove global provider non-use or authorize Send. No automatic continuation occurs.

## Open or attach baker-personal

With the workstation wrapper installed, run `chromiumQ` in WSL to open or attach
the configured `baker-personal` profile through Agent Browser's Remote View.
Set `runtimeProfiles.baker-personal.userDataDir` or register the existing
directory in the profile catalog. An attachment returns the running session's
viewer URL. `agent-browser chromiumq --json` and the local MCP tool
`chromiumq_open_or_attach` include the existing session ID and browser PID
when attached. If a reachable shared host is running an older build, the CLI
reports both generations and the host PID. Have the operator stop that host,
then retry. The new host recreates the browserless entry lane. It can reuse the
verified registered browser and its handoff, and `tab new` can open a tab in
that same browser after verifying the retained process, endpoint and target.
When closing a task's last tab ends its session, a subsequent `tab new` for
that session can return `chromiumq_attachment_unresolved`. Select the
registered chromiumQ session to open the tab.
Page actions still require explicit admission.

Run `agent-browser chromiumq --check` to validate the native Remote View
configuration and inspect the decision against persisted SQLite inventory.
`remoteViewConfigured` reports configuration only. A legacy-only configuration
returns `chromiumq_remote_view_not_configured`. It reports the action, profile path, PID, CDP port,
session and handoff when available. It flags stale sessions using current CDP
targets and leaves state unchanged. For a managed attachment, `worker` is
`unavailable` when the routed worker socket is absent and `unknown` when
the check cannot establish worker readiness. It is `not_applicable` for
other actions. `legacy_unbound` means the existing process has no verified
Remote View desktop binding.

Use `session supervisor prepare <session> --stream-port <port>` to render and
enable a stopped supervisor for the selected native Remote View generation
without starting it. It pins the selected socket directory. The host reads
sealed native settings from its executable generation on every start.
Optional handoff token file paths, header identity and presentation limits can
be supplied in `~/.agent-browser/runtime-host.env`. Keep token values in
their separate private files.

Use `recover-host --apply --term-only` with the reviewed plan digest to stop
the takeover if TERM fails to retire the source host.

Startup refusals do not launch a daemon or start any supervised lanes.
For `runtime_takeover_in_progress`, confirm the takeover has cleared and wait
at least 1000 ms before retrying. For `runtime_takeover_journal_invalid`,
inspect the journal and associated install transaction before retrying.
For `lane_port_occupied`, verify the listener's owner. For
`lane_preflight_failed`, inspect and correct the failed lane check.
`runtime adopt` and chromiumQ repair also refuse host startup with `runtime_takeover_in_progress` while the takeover lock is held or its journal is open.
Supervisor takeover waits up to 65 s for a busy startup lock before reporting `lock busy`.

For a registered chromiumQ session with an ambiguous attachment or a current
target closed externally, run
`agent-browser --session <session> recover-attachment --json`. Recovery verifies
the registered process, profile, CDP endpoint and live target, then uses the
current target's handoff or binds a new one to that target. If the current
target is gone, recovery selects the lexicographically smallest eligible live
target owned by the same session. It refuses recovery if no eligible target
remains or ownership conflicts. Use `--handoff <id>` before `--json` to select a
verified live handoff from the same session. When recovery uses the automatic
fallback, the JSON reports `currentTargetFallback: true` and gives the chosen
ID in `targetId`. The command reports IDs and counts and retires competing fallback
attachments from automatic selection. Their viewer links and all browser tabs
remain intact. The command leaves the browser process, focus and profile
unchanged.

After a Linux or WSL restart, use the same command without `--handoff` for
`chromiumq-baker-personal`. When the stored boot ID differs, the recorded PID
is absent and no process can be using the profile, recovery retires the stale
registration and returns `status: "settled"`. Then run `agent-browser chromiumq`
to open the retained profile. Live or uncertain process evidence prevents
settlement.

For offline attachment preflight, run
`agent-browser chromiumq check --store copy.sqlite --targets page-targets.json`
with a standalone SQLite backup and a JSON array of page target IDs for the
recorded browser. The command reads only those files and reports the attachment
decision, session IDs, and eligibility reasons. It exits 2 if attachment is
refused or the inputs are invalid.

Exit codes are 0 for opened, 3 for attached, and 2 for refused.
If `close` reports `close_incomplete`, the reported browser PID may still be
running.

On Linux, use `agent-browser desktops` for a read-only desktop and Chrome
inventory. Owned browser rows include their Chrome descendants. Read
`rssBytes` as the sum of resident memory, which can count shared pages more
than once. `pssBytes` reports proportional set size when all included
processes have a reading. Treat external displays, unowned browsers, and browsers labeled
`service` by the operator's private `services.json` as observation only. A
configured service browser reports its owner in `ownerSession`.
The default disposable session inactivity limit is 30 minutes.

### Human terminal viewing

For a local X display, a human can run
`agent-browser desktop view --display :N --xauthority PATH` in an interactive
Sixel terminal. The viewer uses the explicit authority file. A human can add
`--input` for keyboard, mouse and bracketed paste while a fresh picture is
visible. This requires XTEST and a safe input directory under
`$XDG_RUNTIME_DIR`. Ctrl+] exits input mode and Ctrl+C goes to the desktop.
The viewer restores its saved terminal settings and disables mouse modes
1003 and 1006 and paste mode 2004. X clients that take over one second to read
a temporary key mapping may show the wrong character.
It refuses agent-marked environments just like `stream view`. Both viewers fit
the pane and skip unchanged pictures. Desktop capture shows a pause message
when it stops.

`agent-browser stream view` is an operator command for an interactive Sixel
terminal. Its frames are human-only. The viewer refuses agent-marked
environments and non-TTY stdout. On an enabled retained managed session, it
uses the authenticated daemon lookup to display the active page, including
after command-session expiry. Viewing does not renew the session. It retains
the last image on a still page and shows the local frame time. On a dropped
connection it clears the image and looks up the active page again. Closing
the last viewer stops the screencast. For registered chromiumQ, the operator runs managed `tab list`
for the session, then `chromiumq --check`, before opening the viewer. For
troubleshooting, use the reason printed by the viewer and the list in
`stream view --help`. For agent observations, use the browser
observation tools above.
