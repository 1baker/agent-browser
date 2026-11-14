// One caller-selected absolute deadline. Bind once: later callers cannot reset
// its clock or enlarge its window. The monotonic bound also prevents wall-clock
// rollback from extending the originally remaining duration.
const contexts = new WeakMap();
const expired = () => { throw new Error('development_transition_selected_deadline_expired'); };

export function developmentDeadline(value, required = false) {
  if (value == null) {
    if (required) throw new Error('development_transition_selected_deadline_required');
    return null; // Unselected ordinary installer/read-only callers retain their contract.
  }
  if (contexts.has(value)) return contexts.get(value);
  if (typeof value !== 'object' || !Number.isSafeInteger(value.expiresAt)
      || value.expiresAt <= 0 || (value.now !== undefined && typeof value.now !== 'function')) {
    throw new Error('development_transition_selected_deadline_invalid');
  }
  const expiresAt = value.expiresAt;
  const now = value.now ?? Date.now;
  const started = performance.now();
  const initial = expiresAt - now();
  const remaining = () => {
    const ms = Math.floor(Math.min(expiresAt - now(), initial - (performance.now() - started)));
    if (!Number.isFinite(ms) || ms <= 0) expired();
    return ms;
  };
  const bound = Object.freeze({
    expiresAt,
    check: () => { remaining(); },
    timeout: (existing) => {
      if (!Number.isSafeInteger(existing) || existing <= 0) {
        throw new Error('development_transition_timeout_invalid');
      }
      return Math.min(existing, remaining());
    },
    // Python checks the same bound immediately before its kernel mutation.
    // Tighten to monotonic remaining time if the wall clock moved backward.
    childExpiry: () => Math.min(expiresAt, Date.now() + remaining()),
  });
  contexts.set(value, bound);
  contexts.set(bound, bound);
  return bound;
}

export function checkDevelopmentDeadline(deadline) {
  developmentDeadline(deadline)?.check();
}

export function developmentDeadlineTimeout(deadline, existing) {
  return developmentDeadline(deadline)?.timeout(existing) ?? existing;
}

// Bound the owned helper process even if it ignores SIGTERM. This does not
// cancel work already accepted by systemd/a kernel operation or undo any effect.
export function developmentDeadlineChildOptions(deadline, existing) {
  return { timeout: developmentDeadlineTimeout(deadline, existing),
    ...(deadline ? { killSignal: 'SIGKILL' } : {}) };
}
