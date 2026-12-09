const PROFILE_BINDING_PATH_FAILURES = Object.freeze([
  'relative_path',
  'leaf_invalid',
  'leaf_unresolved',
  'leaf_symlink',
  'leaf_not_dir',
  'parent_missing',
  'parent_not_dir',
  'path_not_dir',
  'path_resolution',
  'anchor_open',
  'anchor_resolve',
  'anchor_handle_metadata',
  'anchor_path_metadata',
  'leaf_open',
  'io_error',
]);

// The workstation launcher independently allowlists this protocol.
export const ROUTE_OPENER_REASONS = Object.freeze([
  'guac_unreachable',
  'guac_auth_rejected',
  'route_pool_missing',
  'route_url_missing',
  'session_open_refused',
  'private_epoch_hold',
  ...PROFILE_BINDING_PATH_FAILURES.map((sub) => `private_epoch_hold:profile_binding_path:${sub}`),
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
  ...PROFILE_BINDING_PATH_FAILURES.map((sub) => `private_epoch_held:profile_binding_path:${sub}`),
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
      const prefix = 'private_epoch_held:profile_binding_path:';
      return response.error.startsWith(prefix)
        ? `private_epoch_hold:profile_binding_path:${response.error.slice(prefix.length)}`
        : 'private_epoch_hold';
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
