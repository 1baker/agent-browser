import { closeSync, constants, fstatSync, fsyncSync, lstatSync, mkdirSync, openSync,
  readFileSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

const held = new WeakSet();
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
export function withDevelopmentPublicationLock(descriptor, guard, operation, originalDrain = null) {
  if (guard) {
    assertDevelopmentPublication(descriptor, guard);
    return operation(guard);
  }
  const drain = developmentDrainPath(descriptor);
  if (metadata(drain) && !originalDrain) throw new Error('development_transition_drain_held');
  const path = join(descriptor.stateDir, 'convergence', 'workstation.lock');
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  // Same path/format as WorkstationLock. Never reclaim another or stale operation here.
  const bytes = `${process.pid}\n`;
  const identity = writeExclusivePrivate(path, bytes);
  const context = { stateDir: descriptor.stateDir, path, bytes, identity, drain, drainBinding: null };
  held.add(context);
  try {
    if (originalDrain) {
      context.drainBinding = { bytes: originalDrain.bytes, identity: originalDrain.identity };
    }
    assertDevelopmentPublication(descriptor, context);
    return operation(context);
  } finally {
    held.delete(context);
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

/** Emit the already-installed Rust RuntimeAdmissionDrain codec, without claiming task rights. */
export function beginDevelopmentAdmissionDrain(descriptor, guard, transactionId, generationId) {
  assertDevelopmentPublication(descriptor, guard);
  mkdirSync(dirname(guard.drain), { recursive: true, mode: 0o700 });
  const bytes = JSON.stringify({ schemaVersion: 'agent-browser.runtime-adoption.v1',
    transactionId, candidateGenerationId: generationId, transactionRevision: 1,
    recordedAt: new Date().toISOString() });
  const identity = writeExclusivePrivate(guard.drain, bytes);
  guard.drainBinding = { bytes, identity };
  assertDevelopmentPublication(descriptor, guard);
  return { bytes, identity: { dev: identity.dev, ino: identity.ino } };
}

export function finishDevelopmentAdmissionDrain(descriptor, guard) {
  assertDevelopmentPublication(descriptor, guard);
  if (!guard.drainBinding) throw new Error('development_transition_drain_missing');
  unlinkSync(guard.drain);
  syncDirectory(dirname(guard.drain));
  guard.drainBinding = null;
}
