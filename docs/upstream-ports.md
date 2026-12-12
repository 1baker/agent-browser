# Upstream ports

## #912 — Native desktop health

Source: [upstream PR #912](https://github.com/CochranResearchGroup/agent-browser/pull/912), merge `b4875645a3db1c1c7797b5c78ebcc8465b73ce2e`. Fork baseline: `910ce9c7fd0fdd7b42ef4ed4f48981912ce4340f`.

| Upstream commit | Disposition | Verification |
| --- | --- | --- |
| `9032d52f7e0d6c23c7efffe8957324a17c0bd1d3` | Ported the dashboard health projection, query, fixtures and help. Use the native projection when every slot supplies both native health fields. Otherwise apply the existing legacy projection. | Subsystem health fixture reproduces the missing stopped-capacity projection and covers legacy output, stopped capacity, failed start and failed verification. Mounted fixture covers both response shapes and the query. |
| `157f5123b0db7c3814eb95ae60bfd16a4cff69ac` | Skipped the upstream rail-selector wiring. The fork classifier uses dashboard jobs with a different selection model. The existing `test:dashboard-subsystem-health` command remains the entry point for the focused checks. | Direct focused checks use the fork's existing test entry points. |
| `9c1d109580a5074b7cfc69de965bfa83066907f6`, `1e0641fe2eee331a4f62098684541ab91e5386ad`, `631d3813a6b4b1830b4de1f69c44eef4955ff3b6`, `303490396065abcebdf9058701175c8b4511cd2a`, `6c51cae680d8447d7a89a9ea966bb92d030f100e`, `5a0b658f75375dce51c07f6b1a6e28999c7e0179` | Skipped upstream P314 allocation, planning, and coordination changes. | Reviewed the upstream merge against its first parent to identify the behavior-bearing changes. |

The provider dependency is [Remote View #1106](https://github.com/CochranResearchGroup/remote-view/pull/1106), merge `10904f575bc591883003935d7c37bf9b549d4811`. Its physical-slot response adds `observedState` and `requestedState` to `GET /api/v1/slots?health=native`. The dashboard distinguishes intentional stops only when the provider supplies those fields. The fork provider's legacy `slot_summary` response continues to use the same readiness counts, wording and severity. The provider port is tracked separately in #2062 Slice 3.
