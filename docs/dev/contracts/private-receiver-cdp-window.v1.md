# Private receiver CDP transport window

This is a mechanical guard on one already owned CDP client. It is not browser
custody, task authority, a qualified F3 proof, or a complete private receiver.
The Native consumer must independently bind the original physical/formal owner,
caller, task, policy, lease, generation and finite deadline before reserving it.

`CdpClient::begin_private_window(session, absolute_deadline)` returns a
nonserializable client-bound `PrivateWindow`. Empty/invalid session, expired
deadline, occupied client, outstanding ordinary work, previously uncertain work,
or untracked raw traffic refuses entry. There is no retry, reset or recovery
operation in this primitive.

While the window is active, ordinary and inspect/raw sends refuse. Only
`send_private_command` with that same client's permit may dispatch, and only to
the permit's session. The private Native consumer still owns method/target
admission; possession of the transport permit alone is not that admission.
Private command waits use the positive minimum of the requested timeout and
remaining original time. The socket lock, send and response wait share that
absolute bound, with checks at actual send and final result delivery. A timeout
does not retract bytes or prove server cancellation. Missing replies, protocol
errors and dropped/cancelled private futures retain HOLD without replay.

Private raw messages, typed events and transport debug text do not enter public
projection. Once a private epoch has started, public raw/event projection stays
fenced for this client's lifetime, including after mechanical completion: a
late event has no safe causal release marker. Broker event polling returns
`broker_private_observation_held`; it must not manufacture event continuity.
This does not fence a different CDP connection, native desktop input or external
capture. The full Native receiver must cover all relevant owned paths before
claiming `capture_safe` or `peer_input_fenced`.

`PrivateWindow::complete` consumes the permit. The Native consumer may call it
only after independently establishing that its private fields/phase can safely
end. It refuses held, busy or expired state. Success ends command exclusion but
does not reopen public raw/event projection. Dropping a permit never completes
it. No completion flag from caller JSON can construct or invoke this Rust
capability. The primitive is process-local: the Native receiver's durable
original-attempt journal must prevent reconstruction/replay after restart.
## Same-process reconnect replacement

`BrowserManager::reconnect_client` uses
`CdpClient::reconnect_replacement(url)` rather than an unfenced fresh constructor.
This reserves replacement under the same mutex as private begin before any URL
parsing or connection await. Active, abandoned, held, uncertain, permanently
public-fenced, raw-seen, occupied or already-reconnecting clients refuse.
Private entry, ordinary commands and public projection are blocked during the
reservation. A plain check before an await would not provide that exclusion.

The replacement reader starts with its own pending privacy gate, so it cannot
project messages before publication. At the synchronous commit, both gates are
rechecked, the old gate is permanently retired and the new gate is enabled.
No await or caller callback separates that retirement and return. Existing
handles on the old client stay fenced. Permits remain bound to their original
client; none transfer to the new client. A failed/cancelled clean connection
releases only its reservation. Concurrent HOLD or mutex poison never clears,
and refuses publication. A late connection is not private admission.

This closes the selected in-process manager reconnect route only. It is not a
durable target-generation epoch or a replacement for actual receiver authority.
Before any installed or complete-receiver use, the Native owner must still
persist HOLD by target and generation across daemon restart/new construction,
including nonbroker snapshot, screenshot and event consumers. Direct unrelated
constructors or a fresh daemon do not inherit this process-local state. Actual
source/owner/custody/clock/once and private-field admission remain mandatory.

Public unit controls use fake loopback WebSocket peers and deterministic
handshake barriers. They cover reservation races, failure/cancellation, late
HOLD, pending projection and old-client retirement; no real browser or private
state is used. A Source test is not installed or live acceptance.

Private command errors contain stable nonsecret codes. Returned private command
values remain inside the admitted Native process; they must not be logged or
returned through ordinary tools. The later host port must produce real input
acknowledgments, qualified synchronous clock/currentness and independent B3
terminal evidence. Factor acknowledgment alone remains authentication
UNVERIFIED. Source tests of this transport guard do not qualify those operands,
an installed consumer, or a real login.
