# Pinned terminal recovery fixture

Use a disposable checkout at `a009d5cf8830509c7123da95e45c8d1fd56002e3`
with its own Cargo target. Verify HEAD before adding the test-only module.

```bash
test "$(git rev-parse HEAD)" = a009d5cf8830509c7123da95e45c8d1fd56002e3
cp "$candidate_checkout/cli/tests/fixtures/forward-terminal-a009d5cf/old_host.rs" \
  cli/src/native/daemon/pinned_shutdown_fixture.rs
cat >> cli/src/native/daemon.rs <<'RS'

#[cfg(all(test, target_os = "linux"))]
mod pinned_shutdown_fixture;
RS
```

In plain English: add the harness to the historical test crate so it can use
the existing private router, worker and SIGTERM functions.

From the pinned checkout, use the repository's Cargo admission wrapper to
build the `agent-browser` bin test executable with
`test --offline -p agent-browser --bin agent-browser --no-run`.
Use a fresh HOME. Set `AB_PINNED_SHUTDOWN_BINARY` to the absolute path of that
test executable. From the candidate checkout, run the following through
the same admission wrapper with a fresh HOME and an owned target.

```bash
scripts/ci/cargo-safe.sh test --offline -p agent-browser --bin agent-browser -- \
  --ignored --exact workstation_install::tests::forward_converges_after_pinned_old_host_sigterm
```

In plain English: the candidate test creates a disposable child with its own
HOME and a dead loopback CDP connection. The child stores two terminal lanes,
installs the historical SIGTERM handler, then publishes readiness. The
controller reuses its real guarded process retirement, waits for a clean child
exit and requires the marker written after the historical router shuts down.
The child rejects any queued source-socket connection. The candidate completes
takeover and ledger acceptance using the existing replacement-host fixture.
