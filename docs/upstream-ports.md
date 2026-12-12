# Upstream ports

## #912 — Native desktop health

Source: [upstream PR #912](https://github.com/CochranResearchGroup/agent-browser/pull/912), merge `b4875645a3db1c1c7797b5c78ebcc8465b73ce2e`. Fork baseline: `910ce9c7fd0fdd7b42ef4ed4f48981912ce4340f`.

| Upstream commit | Disposition | Verification |
| --- | --- | --- |
| `9032d52f7e0d6c23c7efffe8957324a17c0bd1d3` | Ported the dashboard health projection, query, fixtures and help. Use the native projection when every slot supplies both native health fields. Otherwise apply the existing legacy projection. | Subsystem health fixture reproduces the missing stopped-capacity projection and covers legacy output, stopped capacity, failed start and failed verification. Mounted fixture covers both response shapes and the query. |
| `157f5123b0db7c3814eb95ae60bfd16a4cff69ac` | Skipped the upstream rail-selector wiring. The fork classifier uses dashboard jobs with a different selection model. The existing `test:dashboard-subsystem-health` command remains the entry point for the focused checks. | Direct focused checks use the fork's existing test entry points. |
| `9c1d109580a5074b7cfc69de965bfa83066907f6`, `1e0641fe2eee331a4f62098684541ab91e5386ad`, `631d3813a6b4b1830b4de1f69c44eef4955ff3b6`, `303490396065abcebdf9058701175c8b4511cd2a`, `6c51cae680d8447d7a89a9ea966bb92d030f100e`, `5a0b658f75375dce51c07f6b1a6e28999c7e0179` | Skipped upstream P314 allocation, planning, and coordination changes. | Reviewed the upstream merge against its first parent to identify the behavior-bearing changes. |

The provider dependency is [Remote View #1106](https://github.com/CochranResearchGroup/remote-view/pull/1106), merge `10904f575bc591883003935d7c37bf9b549d4811`. Its physical-slot response adds `observedState` and `requestedState` to `GET /api/v1/slots?health=native`. The dashboard distinguishes intentional stops only when the provider supplies those fields. The fork provider's legacy `slot_summary` response continues to use the same readiness counts, wording and severity. The provider port is tracked separately in #2062 Slice 3.

## Browser-session reaper

Source: upstream tree `b4875645a3db1c1c7797b5c78ebcc8465b73ce2e`, `cli/src/native/browser_session_reaper.rs` and its timing module. Fork baseline: `f736feff4805dfaa93dbdb9769d55cc84fc1fd29` (#2062 Slice 4). The owner and service boundaries are carried by fork #112 (`32af1d05ff622ebd5c9fd085cad9cbcca2521261`) and #115 (`297c6d5949f2b215712da976e802891234042588`).

| Upstream commit | Disposition | Verification |
| --- | --- | --- |
| `a56b77baffb07332edde6c5299b8e7e7f4c747a9`, `daa274729516a6b3f13cc0832e31ea6a9f66ff56` | Adapted the bounded maintenance receipt. The Linux startup and RAM-pressure passes record counts, stage timings and a bounded failure code through the fork's existing private atomic JSON writer. The fork's result has no per-browser deferrals or retention holds, so the port omits those fields and the upstream task readback that consumes them. The fork keeps its existing session and tab expiry policy. | The startup fixture requires one disposable removal and a completed receipt. The receipt fixture checks redaction, permissions and a single attempt when persistence fails. |
| `83b7149aaa8917f2130a60166fd3ba1e8dffdd14`, `bc1361c9484abadbbc36efa6689dee2620f2181e` | Ported worker-local stage and operation timing. Instrumented the existing owner load, refresh, retirement and publication stages. | The timing fixture verifies scoped aggregation and includes operations that return errors. |
| `98e7c3e189d29733397e39158d09ccb5bb20ab85` | Kept the fork's fresh Service State read and guarded retirement transaction. The upstream candidate snapshot and retirement path depend on its worker and retention model. The port calls the fork manager's disposable-only sweep, which rechecks persisted allocation and process identity before effects. The reserved retained profile and registered service profiles stay outside that sweep. | The ownership fixture preserves retained chromiumQ, the registered service browser with a contradictory allocation, and a live root with a stale row but no launch or publication identity. |
| `e78db857f666aa3840521f487739bfa73b566c5a` | Kept the fork's existing retirement history, tab accounting and state publication. Existing periodic session reconciliation and independent spare maintenance keep their own entry points. | Compare the browser-session, desktop inventory and default-parallel service filters against the pinned fork baseline. |

## Linux browser liveness

Source commits `62651d20fc6ed2c40e4d88d6ce043f994fd304e4` and `1d1b01039827e1c18c94206b3392437cb944d1c6`. Fork baseline `f6b12bde0eadb46cd5737d3ad53320975eaffd3f` (#2062 Slice 5).

| Upstream commit | Disposition | Verification |
| --- | --- | --- |
| `62651d20f`, `1d1b01039` | Adapted Linux kernel liveness and birth-token matching for browser-level readback. A matching live instance keeps readback pending without dispatching to the runtime worker. Missing, replaced or ambiguous process evidence goes through the existing full readback. Target readback and effect admission continue to use the full observation and owner checks. | An offline fixture reads a live original with the worker unavailable, and shows that a changed birth token or an apply request still requires the worker. The existing retirement fixture checks that a mismatched live PID is untouched and a dead PID is observed as ended. |

## Bounded native handoff observation

Source commits `34624c567`, `fdc00c204` and `6bb71a8f3`. Fork baseline `f313f915cc59fcd1ad66e03d06e5608c5f98a8a6` (#2062 Slice 6).

| Upstream commit | Disposition | Verification |
| --- | --- | --- |
| `34624c567`, `fdc00c204`, `6bb71a8f3` | Adapt the read-only exact handoff observation and reuse its result within warm preparation and the owner maintenance pass. Retain the fork's active-inventory and published-launch custody join, the provider's check during observation, the live generation readback, and the full preparation and focus checks for effects. | The synthetic owner fixture requires one assignment observation for warm preparation and one use observation for pending maintenance. It also verifies that unrelated retirement data cannot block a pending read, that stale or absent assignments preserve the binding and pending hold, and that competing publication prevents recording first use. Provider-wire fixtures cover exact context, post-read generation changes and missing context. |

## Dashboard same-desktop focus

Source commits `5a3e389b5` and `208678f16`. Fork baseline `f313f915` (#2068, slice 7), rebased onto `c78515ad` after slice 6.

| Upstream commit | Disposition | Verification |
| --- | --- | --- |
| `5a3e389b5` | Adapt the direct signed focus path to the fork's exact browser, session and display allocation binding. Reuse the loaded Native viewer for a fresh matching selection. Route unverified selections and viewer failures through the existing census and handoff rules. | The offline viewport fixture checks a single signed focus dispatch, retained iframe binding and URL, signed handoff for other or unready desktops, and authority denial without a second dispatch. |
| `208678f16` | Register the offline continuity fixture in the fork's dashboard validation job and file classifier. | The dashboard test command runs directly and the classifier fixture selects the dashboard job for a fixture-only change. |
