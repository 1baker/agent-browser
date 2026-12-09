// The workstation launcher independently allowlists this protocol.
export const ROUTE_OPENER_REASONS = Object.freeze([
  'guac_unreachable',
  'guac_auth_rejected',
  'route_pool_missing',
  'route_url_missing',
  'session_open_refused',
  'private_epoch_hold',
  'viewer_launch_failed',
  'timeout',
  'unknown',
]);

// Mirrors is_private_epoch_hold_token in private_receiver.rs. The fixture
// checks equality without reading or invoking the private receiver at runtime.
export const PRIVATE_EPOCH_HOLD_TOKENS = Object.freeze([
  'private_epoch_held:dispatch_registry_open',
  'private_epoch_held:namespace_traverse',
  'private_epoch_held:namespace_owner_mode',
  'private_epoch_held:scope_lock',
  'private_epoch_held:record_read',
  'private_epoch_held:record_active',
  'private_epoch_held:profile_key',
  'private_epoch_held:profile_binding_path',
  'private_epoch_held:profile_binding_identity',
  'private_epoch_held:launch_fence',
]);

export class RouteOpenerError extends Error {
  constructor(reason, message) {
    super(message);
    this.reason = reason;
  }
}

export function agentBrowserFailureReason(result, openingViewer) {
  if (result.error?.code === 'ETIMEDOUT') return 'timeout';
  if (!openingViewer) return 'unknown';
  if (result.error || result.status === null) return 'viewer_launch_failed';

  try {
    const response = JSON.parse(result.stdout);
    if (response?.success === false && PRIVATE_EPOCH_HOLD_TOKENS.includes(response.error)) {
      return 'private_epoch_hold';
    }
  } catch {
    // A malformed child reply can still be a refusal.
  }
  return 'session_open_refused';
}

export function guacamoleFailureReason(result, statusCode, payload) {
  if (result.status === 28) return 'timeout';
  if (result.status === null) return 'unknown';
  if (result.status !== 0) return 'guac_unreachable';
  if (statusCode === 401 || statusCode === 403 ||
      (statusCode >= 200 && statusCode < 300 && payload &&
       (typeof payload.authToken !== 'string' || payload.authToken.length === 0))) {
    return 'guac_auth_rejected';
  }
  return 'unknown';
}

export function reasonLine(success, reportOnly, error) {
  if (success || reportOnly) return '';
  const reason = error instanceof RouteOpenerError && ROUTE_OPENER_REASONS.includes(error.reason)
    ? error.reason
    : 'unknown';
  return `AB_HELPER_REASON=${reason}\n`;
}
