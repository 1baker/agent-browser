import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import {
  PRIVATE_EPOCH_HOLD_TOKENS,
  ROUTE_OPENER_REASONS,
  agentBrowserFailureReason,
  guacamoleFailureReason,
  reasonLine,
  RouteOpenerError,
} from './lib/rdp-route-opener-reasons.js';

function source(path) {
  return readFileSync(new URL(path, import.meta.url), 'utf8');
}

test('Guacamole fixture failures distinguish transport, timeout, auth and unknown', () => {
  assert.equal(guacamoleFailureReason({ status: 7 }), 'guac_unreachable');
  assert.equal(guacamoleFailureReason({ status: 28 }), 'timeout');
  assert.equal(guacamoleFailureReason({ status: 0 }, 401), 'guac_auth_rejected');
  assert.equal(guacamoleFailureReason({ status: 0 }, 403), 'guac_auth_rejected');
  assert.equal(guacamoleFailureReason({ status: 0 }, 200, {}), 'guac_auth_rejected');
  assert.equal(guacamoleFailureReason({ status: 0 }, 502), 'unknown');
  assert.equal(guacamoleFailureReason({ status: 0 }, 200), 'unknown');
});

test('open uses exact private epoch hold errors and collapses other refusal text', () => {
  for (const error of PRIVATE_EPOCH_HOLD_TOKENS) {
    const response = { success: false, error };
    const reason = (payload) => agentBrowserFailureReason({
      status: 1,
      stdout: JSON.stringify(payload),
    }, true);
    const expected = error.startsWith('private_epoch_held:profile_binding_path:')
      ? error.replace('private_epoch_held:', 'private_epoch_hold:')
      : 'private_epoch_hold';
    assert.equal(reason(response), expected);
    assert.equal(reason({ ...response, error: error + ':private_cookie_value' }), 'session_open_refused');
    assert.equal(reason({ ...response, error: ' ' + error }), 'session_open_refused');
    assert.equal(reason({ ...response, success: true }), 'session_open_refused');
  }
  assert.equal(agentBrowserFailureReason({ status: 1, stdout: 'invalid json' }, true), 'session_open_refused');
  assert.equal(agentBrowserFailureReason({ status: 1, stdout: '{}' }, false), 'unknown');
  assert.equal(agentBrowserFailureReason({ error: { code: 'ENOENT' } }, true), 'viewer_launch_failed');
  assert.equal(agentBrowserFailureReason({ error: { code: 'ETIMEDOUT' } }, true), 'timeout');
});

test('profile binding sub-reasons survive opener projection', () => {
  const token = 'private_epoch_held:profile_binding_path:parent_missing';
  const expected = 'private_epoch_hold:profile_binding_path:parent_missing';
  const result = { status: 1, stdout: JSON.stringify({ success: false, error: token }) };
  assert.equal(agentBrowserFailureReason(result, true), expected);
  assert.equal(reasonLine(false, false, new RouteOpenerError(expected, 'fixture')),
    `AB_HELPER_REASON=${expected}\n`);
  result.stdout = JSON.stringify({ success: false, error: token + ':fixture_secret' });
  assert.equal(agentBrowserFailureReason(result, true), 'session_open_refused');
});

test('the failure line excludes raw diagnostics and preserves success and report-only exits', () => {
  const error = new RouteOpenerError('session_open_refused', 'https://example.invalid/?token=fixture');
  assert.equal(reasonLine(false, false, error), 'AB_HELPER_REASON=session_open_refused\n');
  assert.equal(reasonLine(false, false, new Error('private_cookie_value')), 'AB_HELPER_REASON=unknown\n');
  assert.equal(reasonLine(false, false, new RouteOpenerError('private_cookie_value', 'fixture')), 'AB_HELPER_REASON=unknown\n');
  assert.equal(reasonLine(true, false, error), '');
  assert.equal(reasonLine(false, true, error), '');
});

test('supported workstation reasons match in Rust and JavaScript', () => {
  const rust = source('../cli/src/workstation_install.rs');
  const list = rust.match(/const ROUTE_OPENER_REASONS: [^=]+= &\[([^\]]+)\]/)[1];
  assert.deepEqual(ROUTE_OPENER_REASONS, Array.from(list.matchAll(/"([^"]+)"/g), ([, code]) => code));
});

test('epoch hold JSON errors match the private receiver source vocabulary', () => {
  const rust = source('../cli/src/native/guarded_broker/private_receiver.rs');
  const sourceTokens = new Map(Array.from(
    rust.matchAll(/Self::(\w+) => "(private_epoch_held:[a-z_]+)"/g),
    ([, variant, token]) => [variant, token],
  ));
  const recognized = rust.match(/fn is_private_epoch_hold_token[\s\S]+?\[([^\]]+)\]/)[1];
  const tokens = recognized.split(',').map((variant) => variant.trim()).filter(Boolean)
    .map((variant) => {
      assert.ok(sourceTokens.has(variant), variant);
      return sourceTokens.get(variant);
    });
  const pathTokens = Array.from(
    rust.matchAll(/Self::(\w+) =>\s*(?:\{\s*)?"(private_epoch_held:profile_binding_path:[a-z_]+)"/g),
    ([, variant, token]) => [variant, token],
  );
  const pathVariants = rust.match(/const ALL: &\[Self\] = &\[([^\]]+)\]/)[1];
  assert.deepEqual(
    pathVariants.split(',').map((entry) => entry.trim()).filter(Boolean),
    pathTokens.map(([variant]) => `Self::${variant}`),
  );
  assert.deepEqual(PRIVATE_EPOCH_HOLD_TOKENS, [...tokens, ...pathTokens.map(([, token]) => token)]);
  assert.deepEqual(
    ROUTE_OPENER_REASONS.filter((reason) => reason.startsWith('private_epoch_hold:profile_binding_path:')),
    pathTokens.map(([, token]) => token.replace('private_epoch_held:', 'private_epoch_hold:')),
  );
});
