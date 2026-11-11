// Pre-start passive-start v2 capability consumer for the retained DEV transition (work-tracker #157).
//
// Proves, from Source records only, that the sealed candidate named by a transition
// request was built from executable inputs equal to the current reviewed operator
// Source, which declares passive-start v2. It executes no candidate, probes no
// runtime and grants no owner, rights, writer hold or Send authority.
//
// Limit: the seal is an unkeyed digest chain. This proves the sealed records, binary
// and current Source agree with each other; it does not prove who compiled the binary.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, lstatSync, readdirSync, readFileSync, realpathSync } from 'node:fs';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

export const PASSIVE_START_V2_SCHEMA = 'agent-browser.dev-passive-start.v2';
const REQUIRED_INPUTS = ['cli/src/native/daemon/passive_start.rs', 'cli/src/native/daemon.rs'];
const DIRECTORY_ROOTS = { production_shaped: ['packages/dashboard/out'] }; // matches the adapter's recursiveRoots
const ADAPTER = fileURLToPath(new URL('./candidate-build-filesystem-adapter.js', import.meta.url));
const SHA = /^[0-9a-f]{64}$/;

function fail(code, detail) {
  const error = new Error(detail === undefined ? code : `${code}:${detail}`);
  error.code = code;
  throw error;
}

function sha256File(path) {
  return createHash('sha256').update(readFileSync(path)).digest('hex');
}

function readJson(path) {
  return JSON.parse(readFileSync(path, 'utf8'));
}

function regularFile(path) {
  try { return lstatSync(path).isFile(); } catch { return false; }
}

/** candidateBinary must be the sealed copy: <buildRepo>/cli/target/candidate-builds/<d32>/sealed/<exe>. */
export function locateSealedCandidate(candidateBinary) {
  if (typeof candidateBinary !== 'string' || !candidateBinary.startsWith('/')) {
    fail('passive_capability_candidate_location_invalid', 'not absolute');
  }
  let real;
  try { real = realpathSync(candidateBinary); } catch { fail('passive_capability_candidate_location_invalid', 'missing'); }
  if (real !== resolve(candidateBinary) || !regularFile(real)) {
    fail('passive_capability_candidate_location_invalid', 'symlink or not a regular file');
  }
  const sealedDirectory = dirname(real);
  const outputDirectory = dirname(sealedDirectory);
  const builds = dirname(outputDirectory);
  const d32 = basename(outputDirectory);
  if (basename(sealedDirectory) !== 'sealed' || !/^[0-9a-f]{32}$/.test(d32)
      || basename(builds) !== 'candidate-builds' || basename(dirname(builds)) !== 'target'
      || basename(dirname(dirname(builds))) !== 'cli') {
    fail('passive_capability_candidate_location_invalid', 'not a sealed candidate-build path');
  }
  return { binary: real, sealedDirectory, outputDirectory, d32, buildRepo: dirname(dirname(dirname(builds))) };
}

/** Recover the full request digest from the build's unique matching completion receipt. */
export function findCompletionDigest({ buildRepo, d32, sealedDirectory }) {
  const completed = join(buildRepo, 'cli/target/candidate-build-state/completed');
  const matches = (existsSync(completed) ? readdirSync(completed) : [])
    .filter((name) => name.startsWith(d32) && /^[0-9a-f]{64}\.json$/.test(name))
    .filter((name) => {
      try { return readJson(join(completed, name)).sealedArtifactPath === join(sealedDirectory, 'sealed-artifact.json'); }
      catch { return false; }
    });
  if (matches.length === 0) fail('passive_capability_completion_missing', d32);
  if (matches.length > 1) fail('passive_capability_completion_ambiguous', d32);
  return matches[0].slice(0, 64);
}

/** Run the unchanged async adapter verification in a child process so the transition stays synchronous. */
export function lookupSealedSync(buildRepo, plan) {
  const script = `
    const [adapter, repoRoot, planJson] = process.argv.slice(1);
    const { createCandidateBuildFilesystemAdapter } = await import(adapter);
    const found = await createCandidateBuildFilesystemAdapter({ repoRoot }).lookupSealed(JSON.parse(planJson));
    process.stdout.write(JSON.stringify(found));`;
  let out;
  try {
    out = execFileSync(process.execPath, ['--input-type=module', '-e', script, ADAPTER, buildRepo, JSON.stringify(plan)],
      { encoding: 'utf8', timeout: 60000, stdio: ['ignore', 'pipe', 'pipe'] });
  } catch (error) {
    const reason = String(error.stderr || error.message).match(/candidate_build_[a-z_]+/)?.[0] ?? 'verification_failed';
    fail('passive_capability_seal_invalid', reason);
  }
  const found = JSON.parse(out || 'null');
  if (!found) fail('passive_capability_seal_missing', plan.requestDigest.slice(0, 32));
  return found;
}

/** Every sealed executable input must exist unchanged in the operator Source; embedded directories must match exactly. */
export function compareExecutableInputs({ closure, operatorRoot, artifactClass }) {
  const root = realpathSync(operatorRoot);
  const recorded = new Map();
  for (const input of closure.inputs ?? []) {
    if (typeof input?.path !== 'string' || !SHA.test(input.sha256 ?? '') || input.path.startsWith('/')
        || input.path.split('/').includes('..')) fail('passive_capability_closure_invalid', input?.path);
    recorded.set(input.path, input.sha256);
  }
  for (const path of REQUIRED_INPUTS) if (!recorded.has(path)) fail('passive_capability_v2_absent', path);
  for (const [path, digest] of recorded) {
    const current = join(root, path);
    if (!regularFile(current)) fail('passive_capability_input_missing', path);
    if (sha256File(current) !== digest) fail('passive_capability_input_mismatch', path);
  }
  for (const directory of DIRECTORY_ROOTS[artifactClass] ?? []) {
    const base = join(root, directory);
    const walk = (dir) => readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
      entry.isDirectory() ? walk(join(dir, entry.name)) : [relative(root, join(dir, entry.name)).split(sep).join('/')]);
    for (const path of existsSync(base) ? walk(base) : []) {
      if (!recorded.has(path)) fail('passive_capability_input_extra', path);
    }
  }
  if (!readFileSync(join(root, REQUIRED_INPUTS[0]), 'utf8').includes(PASSIVE_START_V2_SCHEMA)) {
    fail('passive_capability_v2_absent', 'operator Source does not declare ' + PASSIVE_START_V2_SCHEMA);
  }
  return recorded;
}

const GENERATED = (path) => path.startsWith('packages/dashboard/out/'); // built output, never tracked

/**
 * Compare committed bytes, not `git status`: assume-unchanged or skip-worktree flags
 * can hide edits from status. Every non-generated input must be a regular tracked
 * blob in HEAD whose bytes match the sealed digest, so operatorCommit is truthful.
 */
function operatorProvenance(operatorRoot, recorded) {
  const git = (args, input) => execFileSync('git', ['-C', operatorRoot, ...args],
    { input, maxBuffer: 1 << 30, timeout: 60000 });
  let commit;
  try { commit = git(['rev-parse', '--verify', 'HEAD^{commit}']).toString().trim(); }
  catch { fail('passive_capability_operator_commit_unavailable'); }
  const tracked = [...recorded.keys()].filter((path) => !GENERATED(path));
  const entries = new Map();
  for (const line of git(['ls-tree', '-r', '-z', commit, '--', ...tracked]).toString().split('\0')) {
    const match = /^(\d+) (\w+) ([0-9a-f]+)\t(.+)$/.exec(line);
    if (match) entries.set(match[4], { mode: match[1], type: match[2], blob: match[3] });
  }
  for (const path of tracked) {
    const entry = entries.get(path);
    if (!entry || entry.type !== 'blob' || !['100644', '100755'].includes(entry.mode)) {
      fail('passive_capability_operator_input_untracked', path);
    }
    const bytes = git(['cat-file', 'blob', entry.blob]);
    if (createHash('sha256').update(bytes).digest('hex') !== recorded.get(path)) {
      fail('passive_capability_operator_commit_mismatch', path);
    }
  }
  return commit;
}

/**
 * The pre-start gate. Throws a stable code before any effect unless the request's
 * sealed candidate is verified and its executable inputs equal the operator Source.
 */
export function assertPassiveCapability({ request, operatorRoot, lookup = lookupSealedSync, provenance = operatorProvenance }) {
  const located = locateSealedCandidate(request.candidateBinary);
  const requestDigest = findCompletionDigest(located);
  const sealed = readJson(join(located.sealedDirectory, 'sealed-artifact.json'));
  const identity = sealed?.identity ?? {};
  if (typeof identity.target !== 'string' || typeof identity.cargoProfile !== 'string') {
    fail('passive_capability_seal_invalid', 'identity');
  }
  const found = lookup(located.buildRepo, {
    requestDigest, outputDirectory: located.outputDirectory, target: identity.target, cargoProfile: identity.cargoProfile,
  });
  if (realpathSync(found.binaryPath) !== located.binary) fail('passive_capability_binary_mismatch', 'path');
  if (found.binarySha256 !== request.candidateSha256 || sha256File(located.binary) !== request.candidateSha256) {
    fail('passive_capability_binary_mismatch', 'sha256');
  }
  const closure = readJson(found.inputClosurePath);
  const paths = compareExecutableInputs({ closure, operatorRoot, artifactClass: identity.artifactClass });
  const manifest = readJson(found.candidateManifestPath);
  return {
    candidateId: found.candidateId,
    binarySha256: found.binarySha256,
    executableInputSha256: identity.executableInputSha256,
    build: { commit: manifest.source?.commit, tree: manifest.source?.tree, state: manifest.source?.state },
    operatorCommit: provenance(operatorRoot, paths),
  };
}
