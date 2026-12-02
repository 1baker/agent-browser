import { developmentDeadlineChildOptions, developmentDeadline } from './development-runtime-deadline.js';
import { execFileSync } from 'node:child_process';
import { closeSync, constants, fstatSync, fsyncSync, lstatSync, mkdirSync, openSync,
  readFileSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

const RENAME_DRAIN = `
import ctypes, os, sys, time
AT_FDCWD, RENAME_NOREPLACE = -100, 1
libc = ctypes.CDLL(None, use_errno=True)
if sys.argv[3] != 'none':
    assert time.time() * 1000 < int(sys.argv[3]), 'selected deadline expired'
if libc.renameat2(AT_FDCWD, os.fsencode(sys.argv[1]), AT_FDCWD,
                  os.fsencode(sys.argv[2]), RENAME_NOREPLACE):
    error = ctypes.get_errno()
    raise OSError(error, os.strerror(error))
`;

const held = new WeakSet();
const deadlines = new WeakMap();
const heldIngress = new WeakMap();
export const developmentDrainPath = (descriptor) =>
  join(descriptor.stateDir, 'runtime-adoption', 'admission-drain.json');

function metadata(path) {
  try { return lstatSync(path); } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
}

export function syncDirectory(path) {
  const fd = openSync(path, constants.O_RDONLY | constants.O_DIRECTORY);
  try { fsyncSync(fd); } finally { closeSync(fd); }
}

export function writeExclusivePrivate(path, bytes) {
  const fd = openSync(path, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL
    | constants.O_NOFOLLOW, 0o600);
  try { writeFileSync(fd, bytes); fsyncSync(fd); return fstatSync(fd); }
  finally { closeSync(fd); syncDirectory(dirname(path)); }
}

function sameFile(path, identity, bytes) {
  let fd;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const actual = fstatSync(fd);
    return actual.isFile() && actual.uid === process.getuid() && (actual.mode & 0o077) === 0
      && actual.dev === identity.dev && actual.ino === identity.ino
      && actual.size === Buffer.byteLength(bytes) && readFileSync(fd).equals(Buffer.from(bytes));
  } catch (error) {
    if (['ENOENT', 'ELOOP'].includes(error.code)) return false;
    throw error;
  } finally { if (fd !== undefined) closeSync(fd); }
}

/** A held process lock coordinates supported publishers; the native drain fences effects. */
export function withDevelopmentPublicationLock(descriptor, guard, operation, originalDrain = null, deadline = null) {
  deadline = developmentDeadline(deadline);
  deadline?.check();
  if (guard) {
    deadline = publicationDeadline(descriptor, guard, deadline);
    deadline?.check();
    return operation(guard);
  }
  const drain = developmentDrainPath(descriptor);
  if (metadata(drain) && !originalDrain) throw new Error('development_transition_drain_held');
  const path = join(descriptor.stateDir, 'convergence', 'workstation.lock');
  deadline?.check();
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  // Same path/format as WorkstationLock. Never reclaim another or stale operation here.
  const bytes = `${process.pid}\n`;
  deadline?.check();
  const identity = writeExclusivePrivate(path, bytes);
  const context = { stateDir: descriptor.stateDir, path, bytes, identity, drain, drainBinding: null };
  held.add(context);
  deadlines.set(context, deadline);
  try {
    if (originalDrain) {
      context.drainBinding = { bytes: originalDrain.bytes, identity: originalDrain.identity };
    }
    assertDevelopmentPublication(descriptor, context);
    deadline?.check();
    return operation(context);
  } finally {
    held.delete(context);
    deadlines.delete(context);
    if (sameFile(path, identity, bytes)) { unlinkSync(path); syncDirectory(dirname(path)); }
  }
}

/** Caller-supplied objects and JSON cannot become an in-process publication guard. */
export function assertDevelopmentPublication(descriptor, guard) {
  if (!held.has(guard) || guard.stateDir !== descriptor.stateDir
      || !sameFile(guard.path, guard.identity, guard.bytes)) {
    throw new Error('development_transition_publication_guard_lost');
  }
  if (guard.drainBinding) {
    if (!sameFile(guard.drain, guard.drainBinding.identity, guard.drainBinding.bytes)) {
      throw new Error('development_transition_drain_changed');
    }
  } else if (metadata(guard.drain)) throw new Error('development_transition_drain_held');
}

/** A nested selected publisher inherits its held lock's deadline, never an unbounded default. */
export function publicationDeadline(descriptor, guard, deadline = null) {
  assertDevelopmentPublication(descriptor, guard);
  const bound = deadlines.get(guard);
  const supplied = developmentDeadline(deadline);
  if (supplied && supplied !== bound) throw new Error('development_transition_deadline_context_changed');
  return bound;
}

export function ingressDeadline(descriptor, token, deadline = null) {
  assertDevelopmentIngressHeld(descriptor, token);
  const bound = heldIngress.get(token).deadline;
  const supplied = developmentDeadline(deadline);
  if (supplied && supplied !== bound) throw new Error('development_transition_deadline_context_changed');
  return bound;
}

/** Emit the already-installed Rust RuntimeAdmissionDrain codec, without claiming task rights. */
export function beginDevelopmentAdmissionDrain(descriptor, guard, transactionId, generationId, deadline = null) {
  deadline = publicationDeadline(descriptor, guard, deadline);
  deadline?.check();
  mkdirSync(dirname(guard.drain), { recursive: true, mode: 0o700 });
  const bytes = JSON.stringify({ schemaVersion: 'agent-browser.runtime-adoption.v1',
    transactionId, candidateGenerationId: generationId, transactionRevision: 1,
    recordedAt: new Date().toISOString() });
  deadline?.check();
  const identity = writeExclusivePrivate(guard.drain, bytes);
  guard.drainBinding = { bytes, identity };
  assertDevelopmentPublication(descriptor, guard);
  return { bytes, identity: { dev: identity.dev, ino: identity.ino } };
}

export function developmentDrainWasReleased(descriptor, originalDrain, receiptPath) {
  return !metadata(developmentDrainPath(descriptor))
    && sameFile(receiptPath, originalDrain.identity, originalDrain.bytes);
}

/** Publish the release by moving the original inode, without a receipt that
 * can exist before the release. An occupied destination or unsupported rename
 * leaves the original operation held for inspection.
 */
export function finishDevelopmentAdmissionDrain(descriptor, guard, receiptPath, deadline = null) {
  deadline = publicationDeadline(descriptor, guard, deadline);
  deadline?.check();
  if (!guard.drainBinding) throw new Error('development_transition_drain_missing');
  execFileSync('/usr/bin/python3', ['-I', '-S', '-c', RENAME_DRAIN, guard.drain, receiptPath, String(deadline?.childExpiry() ?? 'none')],
    { ...developmentDeadlineChildOptions(deadline, 2000), stdio: ['ignore', 'ignore', 'pipe'] });
  if (!developmentDrainWasReleased(descriptor, guard.drainBinding, receiptPath)) {
    throw new Error('development_transition_release_currentness_lost');
  }
  syncDirectory(dirname(guard.drain));
  syncDirectory(dirname(receiptPath));
  guard.drainBinding = null;
}

/** Use the same Linux flock inode as RuntimeHostIngressRepository. The parent
 * retains the inherited open file description after the lock command exits.
 */
export function withDevelopmentIngressLock(descriptor, guard, operation, deadline = null) {
  deadline = publicationDeadline(descriptor, guard, deadline);
  deadline?.check();
  const path = descriptor.runtimeHostIngressState + '.lock';
  const fd = openSync(path, constants.O_RDWR | constants.O_CREAT | constants.O_NOFOLLOW, 0o600);
  try {
    const bound = fstatSync(fd);
    if (!bound.isFile() || bound.uid !== process.getuid() || (bound.mode & 0o022) !== 0) {
      throw new Error('development_transition_ingress_lock_invalid');
    }
    execFileSync('/usr/bin/python3', ['-I', '-S', '-c',
      "import fcntl, sys, time; assert sys.argv[1] == 'none' or time.time() * 1000 < int(sys.argv[1]); fcntl.flock(3, fcntl.LOCK_EX | fcntl.LOCK_NB)",
      String(deadline?.childExpiry() ?? 'none')],
    { stdio: ['ignore', 'ignore', 'pipe', fd], ...developmentDeadlineChildOptions(deadline, 2000) });
    const assertHeld = () => {
      assertDevelopmentPublication(descriptor, guard);
      const current = metadata(path);
      if (!current?.isFile() || current.uid !== bound.uid || current.mode !== bound.mode
          || current.dev !== bound.dev || current.ino !== bound.ino) {
        throw new Error('development_transition_ingress_lock_changed');
      }
    };
    const token = {};
    heldIngress.set(token, { descriptor, assertHeld, deadline });
    try {
      assertHeld();
      deadline?.check();
      return operation(token);
    } finally { heldIngress.delete(token); }
  } finally { closeSync(fd); }
}

export function assertDevelopmentIngressHeld(descriptor, token) {
  const held = heldIngress.get(token);
  if (held?.descriptor !== descriptor) throw new Error('development_transition_ingress_guard_lost');
  held.assertHeld();
}
