# #2074 production runtime host install packet

Chief runs this packet only after the PM acknowledges the reviewed build digest, generation, inputs, exact bootstrap process and recovery boundary. The builder's evidence covers source and offline fixtures. The bastion viewer confirmation belongs to Baker.

## Inputs and pool decision

Review the immutable source PR head and built binary digest. Record the expected current generation, user unit directory, existing supervisor lane inventory, approved lane and free loopback stream port, and the boot-bound selected bootstrap PID and process start token. Set `approved_pid` to the exact bootstrap PID from the private approval record. If the installer has replaced it, stop before takeover and obtain PM acknowledgment of the newly observed PID, generation and process start token. Never signal an old or recycled PID.

Use `ab01-dev` only after the PM accepts the live preflight below. The native named-profile path in `cli/src/native/browser_session_host.rs` delegates placement to the configured owner. The separate exact disposable chromiumQ path in `cli/src/native/browser_session_remote_view.rs` explicitly requires `ab01-dev`. The settings parser accepts a native provider's named pool for a production generation. Live coexistence with a dev provider or an available slot at `:190` needs separate readback.

Pass a private file containing these literal keys to `--remote-view-settings`. Substitute reviewed values for every placeholder before execution.

```dotenv
AGENT_BROWSER_REMOTE_VIEW_APPLICATION=agent-browser
AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE=/ABSOLUTE/REVIEWED/CONTROL-TOKEN-PATH
AGENT_BROWSER_REMOTE_VIEW_DESKTOP_COUNT=1
AGENT_BROWSER_REMOTE_VIEW_ORIGIN=http://127.0.0.1:REVIEWED-PORT
AGENT_BROWSER_REMOTE_VIEW_POOL=ab01-dev
AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN=https://REVIEWED-BASTION-VIEWER
```

In plain English: the installer seals the settings as `support/remote-view.env`, mode 0400, in the new generation. The supervisor reads the executing generation's seal on startup. Keep token contents in their existing private files.

Render `~/.agent-browser/runtime-host.env` from the approved handoff token **path**, header user and presentation limits. Install the supplemental file with mode 0600. The supervisor reads the allowlisted handoff, header and presentation keys. Replace every placeholder with an approved value. Carry any applicable `AGENT_BROWSER_PRESENTATION_PROVIDER_INVENTORY_PATH` only if separately approved for this host.

```dotenv
AGENT_BROWSER_NATIVE_HANDOFF_TOKEN_FILE=/ABSOLUTE/REVIEWED/HANDOFF-TOKEN-PATH
AGENT_BROWSER_GUACAMOLE_HEADER_USER=REVIEWED-HEADER-USER
AGENT_BROWSER_PRESENTATION_WARM_MINIMUM=REVIEWED-COUNT
AGENT_BROWSER_PRESENTATION_HARD_MAXIMUM=REVIEWED-COUNT
AGENT_BROWSER_PRESENTATION_HUMAN_RESERVE=REVIEWED-COUNT
AGENT_BROWSER_PRESENTATION_RECOVERY_RESERVE=REVIEWED-COUNT
AGENT_BROWSER_PRESENTATION_MAX_QUEUE_DEPTH=REVIEWED-COUNT
```

In plain English: this file supplies the additional host settings without replacing the workstation dotenv or changing the Guacamole route configuration.

## Before generation commit

Run from the approved source revision as the production user. Supply `reviewed_binary`, `reviewed_source`, `native_settings`, `host_env_input`, `lane` and `port` as absolute paths or approved literal selectors, as applicable. Use the standard workstation and systemd user paths shown below. Inspect current install and supervisor status. If an upgrade is active, inspect it before any generation staging. For the exact two-host forward-adoption case, use [the committed recovery sequence](#committed-forward-adoption-with-a-stranded-probe-host). Stop if a supervisor already owns a live PID, a lane conflicts, or the first-time install would take over automatically through existing production lane manifests. An already selected reviewed native generation can proceed directly to prepare. Leave the old dev unit and routes in place at this stage.

Record both unit states, including exact enabled/disabled state and their fragment paths. Require the dev runtime host to be inactive or failed with MainPID 0. Require the production unit to be inactive or failed with MainPID 0. Record the previous selector and the install transaction's snapshot and backup reference. Keep the private backup directory outside this repo. These are the exact extra files the packet can create or replace:

```bash
set -euo pipefail
umask 077
backup=$(mktemp -d "$HOME/.agent-browser/2074-backup.XXXXXXXX")
unit=agent-browser-runtime-host.service
dev_unit=agent-browser-dev-runtime-host.service
tracked_paths=(
  .agent-browser/runtime-host.env
  ".config/agent-browser/session-supervisors/$lane.json"
  ".config/systemd/user/$unit"
  ".config/systemd/user/$unit.d/selected-runtime.conf"
  ".config/systemd/user/default.target.wants/$unit"
  .config/systemd/user/agent-browser-session@.service
)
tracked_dirs=(
  ".config/systemd/user/$unit.d"
  .config/systemd/user/default.target.wants
  .config/agent-browser/session-supervisors
)
for dir in "${tracked_dirs[@]}"; do
  if [[ -d "$HOME/$dir" && ! -L "$HOME/$dir" ]]; then
    printf '%s\t%s\n' "$(stat -c %a -- "$HOME/$dir")" "$dir"
  elif [[ -e "$HOME/$dir" || -L "$HOME/$dir" ]]; then
    exit 1
  else
    printf '%s\t%s\n' absent "$dir"
  fi
done > "$backup/directory-modes"
for path in "${tracked_paths[@]}"; do
  if [[ -e "$HOME/$path" || -L "$HOME/$path" ]]; then
    (cd "$HOME" && cp -a --parents -- "$path" "$backup")
  fi
done
for service in "$unit" "$dev_unit"; do
  systemctl --user show "$service" -p LoadState -p ActiveState -p MainPID \
    -p UnitFileState -p FragmentPath > "$backup/$service.state"
done
readlink "$HOME/.local/lib/agent-browser/current" > "$backup/previous-selector"
"$reviewed_binary" install workstation --dry-run --json
```

In plain English: snapshot present files, preserve absence for new files, record unit and selector state, and preview the install. The workstation installer retains its existing transaction backup for the generation and any workstation-managed files.

Run the reviewed binary with the production settings once the snapshot and preview have been checked:

```bash
"$reviewed_binary" install workstation --apply --remote-view-settings "$native_settings" --json
```

In plain English: select the reviewed sealed generation through the installer. This can create a new bootstrap PID. Record the exact install transaction and requalify the selected process before continuing.

If the installer fails before commit, inspect the exact transaction for its advertised rollback action and guards. Use the returned revision, immutable candidate generation and census digest (or `none` for null).

```bash
"$reviewed_binary" install transactions inspect --transaction-id "$tx" --json
"$reviewed_binary" install transactions rollback --transaction-id "$tx" \
  --expected-revision "$revision" --candidate-generation "$candidate" \
  --census-digest "$census" --json
```

In plain English: the supported rollback restores the install transaction's prior state when the transaction is still rollback-eligible. Refresh the guards after any state change. Preserve all snapshots.

## After commit, before takeover

Resolve `selected_binary` from the accepted immutable generation. Verify it matches the reviewed executable digest and the generation binding. Verify the selected bootstrap remains the only host and the PM-approved exact process. Use the approved `lane` and `port`.

```bash
install -m 0600 -- "$host_env_input" "$HOME/.agent-browser/runtime-host.env"
"$selected_binary" session supervisor prepare "$lane" --stream-port "$port" --json
[[ $(systemctl --user show "$unit" -p UnitFileState --value) = enabled ]]
[[ $(systemctl --user show "$unit" -p MainPID --value) = 0 ]]
case "$(systemctl --user show "$unit" -p ActiveState --value)" in
  inactive|failed) ;;
  *) exit 1 ;;
esac
"$selected_binary" doctor remote-view --json > "$backup/native-provider.json"
jq -e '
  .success and (.data.nativeRemoteView |
    .ready and .proofScope == "provider_inventory" and .pool == "ab01-dev"
    and (.poolCapacity |
      .unassignedReadyDesktops >= 1
      and .reservedAssignments < .configuredCapacity
      and .reservedAssignments < .policyMaximumReserved))' \
  "$backup/native-provider.json"
bash "$reviewed_source/scripts/install-agent-browser-privileges.sh" --check-lease-authority
"$selected_binary" session supervisor recover-host --dry-run --json > "$backup/takeover-plan.json"
jq -e --argjson pid "$approved_pid" '
  .success and .data.disposition == "ready_for_takeover"
  and .data.selectedBackend.pid == $pid and (.data.planDigest | length == 64)
' "$backup/takeover-plan.json"
plan_digest=$(jq -er '.data.planDigest' "$backup/takeover-plan.json")
```

In plain English: render and enable the native supervisor, verify it is still inactive with MainPID 0, then check the exact pool, authenticated inventory, free ready capacity, existing protected lease authority and the exact browserless takeover plan. These preflight checks do not reserve a desktop or open a browser. Use read-only provider evidence to confirm the expected `:190` slot before cutting over. If any check fails, abort before retiring the bootstrap or the dev unit. Restore just the new supervisor overlays and supplemental file with the restore procedure below so the failed preflight leaves those inputs as found.

## Takeover and acceptance

Use the fresh plan digest only while the acknowledged identity and evidence still match. The guarded apply rechecks the binding, acquires admission drain, sends TERM through the verified process handle, proves exit, then starts the enabled user unit. A refused or uncertain apply needs transaction inspection before any retry.

```bash
systemctl --user disable "$dev_unit"
"$selected_binary" session supervisor recover-host --apply --term-only \
  --expected-plan-digest "$plan_digest" --json
systemctl --user restart "$unit"
"$selected_binary" install doctor --json > "$backup/install-doctor.json"
unit_pid=$(systemctl --user show "$unit" -p MainPID --value)
[[ "$unit_pid" =~ ^[1-9][0-9]*$ ]]
jq -e --argjson pid "$unit_pid" '
  .data.runtimeMultiplicity.counts.runtimeHosts == 1
  and any(.data.daemonListenerInventory.listeners[];
    .pid == $pid and (.socketPath | endswith("/runtime-host.sock")))
' "$backup/install-doctor.json"
"$selected_binary" chromiumq --check > "$backup/chromiumq-before.json"
jq -e '.remoteViewConfigured == true' "$backup/chromiumq-before.json"
open_exit=0
"$selected_binary" chromiumq --json > "$backup/chromiumq.json" || open_exit=$?
(( open_exit == 0 || open_exit == 3 ))
"$selected_binary" chromiumq --check > "$backup/chromiumq-after.json"
browser_pid=$(jq -er '.pid | select(type == "number" and . > 0)' "$backup/chromiumq-after.json")
profile_dir=$(jq -er '.profilePath' "$backup/chromiumq-after.json")
ps -o pid=,args= -p "$browser_pid" | grep -F -- "--user-data-dir=$profile_dir" > /dev/null
case "$(readlink -f "/proc/$browser_pid/exe")" in
  "$HOME"/.local/share/chromiumQ/*) ;;
  *) exit 1 ;;
esac
tr '\0' '\n' < "/proc/$browser_pid/environ" | grep -Fx 'DISPLAY=:190' > /dev/null
```

In plain English: disable the failed dev host's boot link, transfer the exact bootstrap to the supervisor, restart once to verify durable startup, and prove one runtime host. Confirm the doctor/selected ingress PID is the unit's MainPID. Open only the requested baker-personal chromiumQ viewer. Keep the returned viewer URL private.

The second `--check` locates the PID after a cold open. The process arguments, executable symlink and display value supply independent local proof. Have Baker confirm that the bastion viewer displays the requested browser before proceeding to the crash check.

```bash
old_pid=$(systemctl --user show "$unit" -p MainPID --value)
[[ "$old_pid" =~ ^[1-9][0-9]*$ ]]
systemctl --user kill --kill-whom=main --signal=SIGKILL "$unit"
deadline=$((SECONDS + 60))
new_pid=0
while (( SECONDS < deadline )); do
  new_pid=$(systemctl --user show "$unit" -p MainPID --value)
  if [[ "$new_pid" =~ ^[1-9][0-9]*$ && "$new_pid" != "$old_pid" ]] &&
     systemctl --user is-active --quiet "$unit"; then
    break
  fi
  sleep 1
done
(( SECONDS < deadline ))
[[ "$new_pid" =~ ^[1-9][0-9]*$ && "$new_pid" != "$old_pid" ]]
"$selected_binary" install doctor --json > "$backup/install-doctor-after-crash.json"
jq -e --argjson pid "$new_pid" '
  .data.runtimeMultiplicity.counts.runtimeHosts == 1
  and any(.data.daemonListenerInventory.listeners[];
    .pid == $pid and (.socketPath | endswith("/runtime-host.sock")))
' "$backup/install-doctor-after-crash.json"
```

In plain English: signal the unit's main process only and verify systemd publishes a different active MainPID within 60 seconds. Confirm that the selected ingress and doctor still show one host. The offline fixture does not certify this live gate.

## Exact overlay restore and post-commit recovery

Use overlay restore only before takeover starts, while the prepared production unit remains inactive and the bootstrap is still selected. Keep any product installer state on its own transaction boundary. Review the snapshot paths and unit states before restoring. If the dev unit had been enabled and was disabled by this packet before takeover, restore the original link using the recorded enablement mode.

```bash
[[ $(systemctl --user show "$unit" -p MainPID --value) = 0 ]]
for path in "${tracked_paths[@]}"; do
  if [[ -e "$backup/$path" || -L "$backup/$path" ]]; then
    rm -f -- "$HOME/$path"
    cp -a -- "$backup/$path" "$HOME/$path"
  else
    rm -f -- "$HOME/$path"
  fi
done
while IFS=$'\t' read -r mode dir; do
  if [[ "$mode" = absent ]]; then
    if [[ -d "$HOME/$dir" ]]; then rmdir -- "$HOME/$dir"; fi
  else
    chmod -- "$mode" "$HOME/$dir"
  fi
done < "$backup/directory-modes"
systemctl --user daemon-reload
case "$(sed -n 's/^UnitFileState=//p' "$backup/$dev_unit.state")" in
  enabled) systemctl --user enable "$dev_unit" ;;
  enabled-runtime) systemctl --user enable --runtime "$dev_unit" ;;
  disabled|static|masked|masked-runtime|not-found|'') ;;
  *) exit 1 ;;
esac
```

In plain English: restore each tracked file or exact absence and reload the unit manager. Restore dev boot enablement if needed and leave its former inactive or failed runtime state alone. The backup and source packet stay available for review.

After generation commit, follow the product's supported forward recovery. Never restore the generation selector or transaction ledger by copying files. If install inspection advertises `resume`, use its fresh guards. If the supervisor takeover has crossed its TERM seam, use its reported exact transaction and revision and confirm the source is absent. A blocked or uncertain recovery stays blocked for the PM.

```bash
"$reviewed_binary" install transactions inspect --transaction-id "$tx" --json
"$reviewed_binary" install transactions resume --transaction-id "$tx" \
  --expected-revision "$revision" --candidate-generation "$candidate" \
  --census-digest "$census" --json
"$selected_binary" session supervisor recover-host --resume \
  --transaction-id "$takeover_tx" --expected-revision "$takeover_revision" --json
```

In plain English: resume only the applicable named transaction and use the guards for that transaction. The workstation resume and supervisor resume are distinct recovery commands. Run the acceptance checks again after the corresponding transaction reaches ready state.

## Committed forward adoption with a stranded probe host

Obtain a fresh explicit operator approval for this exact sequence. Use the absolute path of the standalone recovery controller built from the reviewed source head. Keep the already committed sealed candidate selected. Check the controller digest independently of the installed candidate digest. The controller runs transaction resume in-process. The selected sealed candidate still supplies the runtime and the prepare-only command.

Verify that the backed-up, approved supplemental `runtime-host.env` has been installed as specified in the packet inputs. Complete the approved provider and privilege preflights before runtime retirement. Qualify the recorded source against the selected ingress backend, current boot, live PID, start token, executable digest and socket. Require the recorded historical candidate to be absent. Qualify the only other listener against the committed candidate digest, live PID, start token, socket and transaction admission revision. Confirm the managed dashboard already selects the candidate, the supervisor is stopped with no lane manifests and the approved stream port is free. Keep these records private.

Use an absolute path to a private, reviewed JSON request with the fields `ingressRevision`, `sourcePid`, `sourceStartToken`, `probePid`, `probeStartToken`, `lane` and `streamPort`. Use numeric JSON fields for the ingress revision, PIDs and port. Obtain the transaction ID, revision, candidate generation and census digest from the fresh inspect result. Stop if the inspect result describes a different transaction or admission owner.

```bash
set -euo pipefail
test "$(sha256sum -- "$reviewed_controller" | cut -d ' ' -f 1)" = "$reviewed_controller_sha256"
test "$(stat -c '%a' -- "$HOME/.agent-browser/runtime-host.env")" = 600
cmp -s -- "$host_env_input" "$HOME/.agent-browser/runtime-host.env"
"$reviewed_controller" install transactions inspect --transaction-id "$tx" --json
"$reviewed_controller" install transactions resume --transaction-id "$tx" \
  --expected-revision "$revision" --candidate-generation "$candidate" \
  --census-digest "$census" --forward-host-recovery "$reviewed_request" --json
"$reviewed_controller" install transactions inspect --transaction-id "$tx" --json
"$selected_binary" session supervisor status "$lane" --json
```

In plain English: verify the controller build, inspect the existing transaction, resume with the exact reviewed host evidence, then confirm acceptance and the supervisor lane. The recovery commits candidate ingress with the recorded source as fallback, prepares the lane without starting it, finalizes each committed handoff over the authenticated source socket, and retires the source. Takeover starts the supervisor only after the probe has exited. Check the new unit MainPID, executable digest and start token against the sole selected runtime listener, the enabled unit and manifest, and `admissionDraining: false`.

Requalify the PIDs and start tokens before each mutating step. The controller repeats host qualification before prepare, each finalize, source retirement, and takeover. Stop if the controller or candidate seal, selector, transaction or drain revision, host count, peer identity, lane, port, dashboard selection or unit ownership changes. Stop on any failed command or uncertain reply. In particular, do not rerun resume, adopt-forward, or finalize after `forward_recovery_effect_requires_review` or a partial-effect failure. Preserve the transaction and drain and report the checkpoint to the PM. No hand-written ledger changes or plain supervisor install are part of this path.

### Resume after an interrupted handoff finalize

Terminal qualification matches the handoff descriptors and repeats the three
OS absence checks around the owner registry recheck. It observes the old host
through process and socket metadata. The peer tab query was removed because
the old shared route can write browser activity before returning an error.

Use this sequence when fresh inspection still shows the interrupted handoff
finalize checkpoint (transaction revision 22 and ingress revision 60 in the
reviewed case). Start with the standalone reviewed controller and private
request described above. Use the transaction guards from a fresh inspect.
For the request, use the current
ingress revision, the old host from the fallback slot, and the existing
candidate from the selected slot. Bind both hosts by their recorded birth
tokens. Take the lane and stream port from the existing production manifest.

```bash
set -euo pipefail
test "$(sha256sum -- "$reviewed_controller" | cut -d ' ' -f 1)" = "$reviewed_controller_sha256"
"$reviewed_controller" install transactions resume --transaction-id "$tx" \
  --expected-revision "$revision" --candidate-generation "$candidate" \
  --census-digest "$census" --forward-host-recovery "$reviewed_request" --qualify-only
```

In plain English: rehearse the guarded recovery and require a zero exit with
`result: "pass"`. Checks that need recovery effects are marked `not_run`.
Obtain fresh approval for the exact resume after the rehearsal passes.

Verify that the production unit is loaded and inactive with MainPID 0. For
an enabled unit, leave its boot link enabled and keep the user manager
running through completion. For a disabled unit, leave it disabled and
allow only the transaction's supervised start after the probe has exited.
Use the same guarded resume in either case. Preserve the already prepared
manifest and supplemental environment.

```bash
set -euo pipefail
test "$(sha256sum -- "$reviewed_controller" | cut -d ' ' -f 1)" = "$reviewed_controller_sha256"
test "$(stat -c '%a' -- "$HOME/.agent-browser/runtime-host.env")" = 600
cmp -s -- "$host_env_input" "$HOME/.agent-browser/runtime-host.env"
test "$(systemctl --user show "$unit" -p ActiveState --value)" = inactive
test "$(systemctl --user show "$unit" -p MainPID --value)" = 0
unit_state=$(systemctl --user show "$unit" -p UnitFileState --value)
case "$unit_state" in enabled|disabled) ;; *) exit 1 ;; esac
"$reviewed_controller" install transactions inspect --transaction-id "$tx" --json
"$reviewed_controller" install transactions resume --transaction-id "$tx" \
  --expected-revision "$revision" --candidate-generation "$candidate" \
  --census-digest "$census" --forward-host-recovery "$reviewed_request" --json
"$reviewed_controller" install transactions inspect --transaction-id "$tx" --json
"$selected_binary" session supervisor status "$lane" --json
test "$(systemctl --user show "$unit" -p UnitFileState --value)" = "$unit_state"
```

In plain English: check the controller, stopped unit and frozen transaction.
Before retiring the old host, the controller matches terminal descriptors
and checks the recorded browser identity, process group and profile directory
on both sides of the owner registry recheck. It verifies absence again before
taking over the probe. Verify
acceptance, released admission and one selected host whose PID and executable
match the supervisor, with no fallback. A refusal or uncertain result ends
this sequence. Preserve the checkpoint for review. Provider assignments and
opening a browser are outside this recovery.
