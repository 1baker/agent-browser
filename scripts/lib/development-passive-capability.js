import { developmentDeadlineChildOptions, developmentDeadline, checkDevelopmentDeadline } from './development-runtime-deadline.js';
// Pre-start passive-start v2 capability consumer for the retained DEV transition (work-tracker #157).
//
// Proves, from Source records only, that the sealed candidate named by a transition
// request was built for the supported native context from executable inputs equal to
// the current committed operator Source, which declares passive-start v2. Every sealed
// record is read ONCE; the verified in-memory snapshot is the only thing consumed.
// It executes no candidate, probes no runtime and grants no owner, rights, writer hold
// or Send authority.
//
// Limit: the seal is an unkeyed digest chain. This proves the sealed records, binary
// and Source agree with each other; it does not prove who compiled the binary.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, lstatSync, readdirSync, readFileSync, realpathSync } from 'node:fs';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { candidateBuildProfile, candidateBuildRequestDigest } from './candidate-build-executor.js';
import { candidateBuildArtifactPaths, verifySealedSnapshot } from './candidate-build-filesystem-adapter.js';

export const PASSIVE_START_V2_SCHEMA = 'agent-browser.dev-passive-start.v2';
const PASSIVE_START = 'cli/src/native/daemon/passive_start.rs';
const REQUIRED_INPUTS = [PASSIVE_START, 'cli/src/native/daemon.rs'];
const DIRECTORY_ROOTS = { production_shaped: ['packages/dashboard/out'] }; // the adapter's recursiveRoots
const SUPPORTED_CLASSES = new Set(['fast_iteration', 'production_shaped']);
const SHA = /^[0-9a-f]{64}$/;
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');
const REVIEWED_BUILD_ENVIRONMENT = new Map([
  ['AGENT_BROWSER_CARGO_CACHE', sha256('off')],
  ['AGENT_BROWSER_CARGO_FAST_LINKER', sha256('off')],
  ['CARGO_NET_OFFLINE', sha256('true')],
]);

/** Build-time source-control provenance Cargo records via build.rs; never an operator input. */
export const isSourceControlInput = (path) => path === '.git/HEAD' || path === '.git/packed-refs'
  || path.startsWith('.git/refs/');
const GENERATED = (path) => path.startsWith('packages/dashboard/out/'); // built output, never tracked
/** Build configuration that can change a binary without appearing in Cargo dep-info. */
const BUILD_CONFIGURATION_FILES = ['.cargo/config', '.cargo/config.toml', 'rust-toolchain', 'rust-toolchain.toml'];
const OUTPUT_DIRECTORY_CONFIGURATION = Buffer.from('[build]\ntarget-dir = "cli/target"\n');
const CDP_GENERATOR_INPUTS = ['crates/agent-browser-cdp/build.rs',
  'crates/agent-browser-cdp/cdp-protocol/browser_protocol.json',
  'crates/agent-browser-cdp/cdp-protocol/js_protocol.json'];

function fail(code, detail) {
  const error = new Error(detail === undefined ? code : `${code}:${detail}`);
  error.code = code;
  throw error;
}

function regularFile(path) {
  try { return lstatSync(path).isFile(); } catch { return false; }
}

/** The native target this DEV host can run. */
export function supportedNativeTarget(platform = process.platform, arch = process.arch) {
  if (platform !== 'linux') fail('passive_capability_context_unsupported', `platform ${platform}`);
  const triple = { x64: 'x86_64-unknown-linux-gnu', arm64: 'aarch64-unknown-linux-gnu' }[arch];
  if (!triple) fail('passive_capability_context_unsupported', `arch ${arch}`);
  return triple;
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

/** Read every sealed record exactly once. */
function readSnapshot(located, deadline) {
  checkDevelopmentDeadline(deadline);
  const completedDir = join(located.buildRepo, 'cli/target/candidate-build-state/completed');
  const sealedPath = join(located.sealedDirectory, 'sealed-artifact.json');
  const receipts = (existsSync(completedDir) ? readdirSync(completedDir) : [])
    .filter((name) => name.startsWith(located.d32) && /^[0-9a-f]{64}\.json$/.test(name))
    .map((name) => {
      checkDevelopmentDeadline(deadline);
      try { return { name, receipt: JSON.parse(readFileSync(join(completedDir, name), 'utf8')) }; }
      catch { return { name, receipt: null }; }
    })
    .filter(({ receipt }) => receipt?.sealedArtifactPath === sealedPath);
  if (receipts.length === 0) fail('passive_capability_completion_missing', located.d32);
  if (receipts.length > 1) fail('passive_capability_completion_ambiguous', located.d32);
  const { name, receipt } = receipts[0];
  const read = (file) => {
    checkDevelopmentDeadline(deadline);
    const bytes = readFileSync(join(located.sealedDirectory, file));
    checkDevelopmentDeadline(deadline);
    return bytes;
  };
  try {
    return {
      completedPath: join(completedDir, name),
      fileDigest: name.slice(0, 64),
      receipt,
      sealed: JSON.parse(read('sealed-artifact.json').toString('utf8')),
      binaryBytes: readFileSync(located.binary),
      manifestBytes: read('candidate-manifest.json'),
      supportBytes: read('build-support-manifest.json'),
      closure: JSON.parse(read('executable-input-closure.json').toString('utf8')),
    };
  } catch (error) {
    checkDevelopmentDeadline(deadline);
    fail('passive_capability_seal_invalid', error.code ?? 'unreadable');
  }
}

/** The supported native build context, from the same profile helper that creates build plans. */
function assertSupportedContext(identity, context, target) {
  const profile = SUPPORTED_CLASSES.has(identity.artifactClass) ? candidateBuildProfile(identity.artifactClass) : null;
  if (!profile) fail('passive_capability_context_unsupported', `class ${identity.artifactClass}`);
  const environment = context.reviewedEnvironmentInputs;
  const reviewedEnvironment = environment && typeof environment === 'object' && !Array.isArray(environment)
    && Object.entries(environment).every(([name, digest]) => REVIEWED_BUILD_ENVIRONMENT.get(name) === digest);
  const checks = [
    ['target', identity.target === target && context.target === target],
    ['toolchain', typeof identity.toolchain === 'string' && context.toolchain === identity.toolchain],
    ['cargoProfile', identity.cargoProfile === profile.cargoProfile && context.cargoProfile === profile.cargoProfile],
    ['resolvedBuildProfile', isDeepStrictEqual(identity.resolvedBuildProfile, profile.resolvedBuildProfile)
      && isDeepStrictEqual(context.resolvedBuildProfile, profile.resolvedBuildProfile)],
    ['features', isDeepStrictEqual(identity.features, []) && isDeepStrictEqual(context.features, [])],
    ['reviewedEnvironmentInputs', reviewedEnvironment],
  ];
  for (const [field, ok] of checks) if (!ok) fail('passive_capability_context_unsupported', field);
}

/** Committed operator Source: tracked blobs at HEAD, read through git (not `git status`). */
function committedSource(operatorRoot, revision = 'HEAD', { deadline = null, runGit = execFileSync } = {}) {
  const git = (args) => {
    const result = runGit('git', ['-C', operatorRoot, ...args], {
      maxBuffer: 1 << 30, ...developmentDeadlineChildOptions(deadline, 60000), stdio: ['ignore', 'pipe', 'pipe'],
    });
    checkDevelopmentDeadline(deadline);
    return result;
  };
  let commit;
  try { commit = git(['rev-parse', '--verify', `${revision}^{commit}`]).toString().trim(); }
  catch { checkDevelopmentDeadline(deadline); fail('passive_capability_operator_commit_unavailable'); }
  const entries = new Map();
  for (const line of git(['ls-tree', '-r', '-z', commit]).toString().split('\0')) {
    checkDevelopmentDeadline(deadline);
    const match = /^(\d+) (\w+) ([0-9a-f]+)\t(.+)$/.exec(line);
    if (match) entries.set(match[4], { mode: match[1], type: match[2], blob: match[3] });
  }
  const blob = (path) => {
    const entry = entries.get(path);
    if (!entry || entry.type !== 'blob' || !['100644', '100755'].includes(entry.mode)) {
      fail('passive_capability_operator_input_untracked', path);
    }
    return git(['cat-file', 'blob', entry.blob]);
  };
  return {
    commit,
    paths: [...entries.keys()],
    blob,
    treeSha256: () => sha256(git(['cat-file', 'tree', `${commit}^{tree}`])),
  };
}

function originalBuildSource(root, buildSource, context) {
  checkDevelopmentDeadline(context.deadline);
  if (buildSource?.state !== 'clean' || !/^[0-9a-f]{40}$/.test(buildSource.commit ?? '')
      || !SHA.test(buildSource.tree ?? '')) fail('passive_capability_build_source_unqualified');
  try {
    const original = committedSource(root, buildSource.commit, context);
    if (original.commit !== buildSource.commit || original.treeSha256() !== buildSource.tree) {
      fail('passive_capability_build_source_unqualified');
    }
    checkDevelopmentDeadline(context.deadline);
    return original;
  } catch { checkDevelopmentDeadline(context.deadline); fail('passive_capability_build_source_unqualified'); }
}

/** Qualify only the unchanged output-directory setting using the original clean build Source. */
function verifyOutputDirectoryConfiguration(root, path, source, buildSource, context) {
  checkDevelopmentDeadline(context.deadline);
  if (path !== '.cargo/config.toml' || !source.paths.includes(path)
      || !source.blob(path).equals(OUTPUT_DIRECTORY_CONFIGURATION)
      || !readFileSync(join(root, path)).equals(OUTPUT_DIRECTORY_CONFIGURATION)) {
    fail('passive_capability_input_unsealed', path);
  }
  try {
    if (!originalBuildSource(root, buildSource, context).blob(path).equals(OUTPUT_DIRECTORY_CONFIGURATION)) {
      fail('passive_capability_input_unsealed', path);
    }
  } catch { checkDevelopmentDeadline(context.deadline); fail('passive_capability_input_unsealed', path); }
  checkDevelopmentDeadline(context.deadline);
  return sha256(OUTPUT_DIRECTORY_CONFIGURATION);
}

function isGeneratedCdpInput(path, buildRoot, plan) {
  if (!buildRoot || !plan) return false;
  const prefix = relative(buildRoot, join(plan.outputDirectory, plan.target, plan.cargoProfile, 'build'))
    .split(sep).join('/') + '/';
  return path.startsWith(prefix) && /^agent-browser-cdp-[a-f0-9]{16}\/out\/cdp_generated\.rs$/.test(path.slice(prefix.length));
}

/** Retain the original generated bytes, bound to their sealed recipe and original clean Source. */
function verifyGeneratedCdpInput(path, digest, recorded, buildRoot, operatorRoot, buildSource, context) {
  checkDevelopmentDeadline(context.deadline);
  if (!CDP_GENERATOR_INPUTS.every((input) => recorded.has(input))) {
    fail('passive_capability_generated_input_unqualified', path);
  }
  const generated = join(buildRoot, path);
  if (!regularFile(generated) || realpathSync(generated) !== generated
      || sha256(readFileSync(generated)) !== digest) fail('passive_capability_input_mismatch', path);
  const original = originalBuildSource(operatorRoot, buildSource, context);
  for (const input of CDP_GENERATOR_INPUTS) {
    checkDevelopmentDeadline(context.deadline);
    if (sha256(original.blob(input)) !== recorded.get(input)) {
      fail('passive_capability_generated_input_unqualified', input);
    }
  }
  checkDevelopmentDeadline(context.deadline);
  return digest;
}

/** Every operator-comparable sealed input must equal both the committed blob and the working file. */
export function compareExecutableInputs({ closure, operatorRoot, artifactClass, buildSource, buildRoot, plan,
  source, deadline = null, runGit = execFileSync }) {
  deadline = developmentDeadline(deadline);
  deadline?.check();
  const context = { deadline, runGit };
  source ??= committedSource(operatorRoot, 'HEAD', context);
  const root = realpathSync(operatorRoot);
  const recorded = new Map();
  const sourceControl = {};
  const configuration = {};
  const generated = {};
  for (const input of closure.inputs ?? []) {
    deadline?.check();
    if (typeof input?.path !== 'string' || !SHA.test(input.sha256 ?? '') || input.path.startsWith('/')
        || input.path.split('/').includes('..')) fail('passive_capability_closure_invalid', input?.path);
    if (isSourceControlInput(input.path)) sourceControl[input.path] = input.sha256;
    else recorded.set(input.path, input.sha256);
  }
  for (const path of REQUIRED_INPUTS) if (!recorded.has(path)) fail('passive_capability_v2_absent', path);
  for (const [path, digest] of recorded) {
    deadline?.check();
    if (isGeneratedCdpInput(path, buildRoot, plan)) {
      if (Object.keys(generated).length) fail('passive_capability_generated_input_ambiguous');
      generated[path] = verifyGeneratedCdpInput(path, digest, recorded, buildRoot, root, buildSource, context);
      continue;
    }
    const current = join(root, path);
    if (!regularFile(current)) fail('passive_capability_input_missing', path);
    if (sha256(readFileSync(current)) !== digest) fail('passive_capability_input_mismatch', path);
    if (!GENERATED(path) && sha256(source.blob(path)) !== digest) fail('passive_capability_operator_commit_mismatch', path);
  }
  for (const path of BUILD_CONFIGURATION_FILES) {
    deadline?.check();
    let stat;
    try { stat = lstatSync(join(root, path)); }
    catch (error) {
      if (error.code === 'ENOENT' && !source.paths.includes(path)) continue;
      fail('passive_capability_input_unsealed', path);
    }
    if (!stat.isFile()) fail('passive_capability_input_unsealed', path);
    if (!recorded.has(path)) {
      configuration[path] = verifyOutputDirectoryConfiguration(root, path, source, buildSource, context);
    }
  }
  for (const directory of DIRECTORY_ROOTS[artifactClass] ?? []) {
    deadline?.check();
    const base = join(root, directory);
    const walk = (dir) => {
      deadline?.check();
      return readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
        entry.isDirectory() ? walk(join(dir, entry.name)) : [relative(root, join(dir, entry.name)).split(sep).join('/')]);
    };
    for (const path of existsSync(base) ? walk(base) : []) {
      if (!recorded.has(path)) fail('passive_capability_input_extra', path);
    }
  }
  if (!source.blob(PASSIVE_START).toString('utf8').includes(PASSIVE_START_V2_SCHEMA)) {
    fail('passive_capability_v2_absent', 'committed Source does not declare ' + PASSIVE_START_V2_SCHEMA);
  }
  deadline?.check();
  return { operatorCommit: source.commit, sourceControl, configuration, generated };
}

/**
 * The pre-start gate. Throws a stable code before any effect unless the request's sealed
 * candidate verifies as one snapshot and matches the supported context and operator Source.
 */
export function assertPassiveCapability({ request, operatorRoot, target = supportedNativeTarget(), deadline = null, runGit = execFileSync }) {
  deadline = developmentDeadline(deadline);
  deadline?.check();
  const located = locateSealedCandidate(request.candidateBinary);
  deadline?.check();
  const snap = readSnapshot(located, deadline);
  deadline?.check();
  const identity = snap.sealed?.identity ?? {};
  const plan = {
    requestDigest: snap.fileDigest, outputDirectory: located.outputDirectory,
    target: identity.target, cargoProfile: identity.cargoProfile,
  };
  let verified;
  try {
    verified = verifySealedSnapshot({ plan, ...snap });
    deadline?.check();
  } catch (error) {
    deadline?.check();
    fail('passive_capability_seal_invalid', String(error.message).match(/candidate_build_[a-z_]+/)?.[0] ?? 'verification_failed');
  }
  if (candidateBuildArtifactPaths(plan).copiedBinary !== located.binary) {
    fail('passive_capability_binary_mismatch', 'path');
  }
  if (verified.binarySha256 !== request.candidateSha256) fail('passive_capability_binary_mismatch', 'sha256');
  const manifest = JSON.parse(snap.manifestBytes.toString('utf8'));
  // The complete build-request binding, recomputed with the helper that created it.
  const requestDigest = candidateBuildRequestDigest({
    schemaVersion: 'agent-browser.candidate-build-request.v1', artifactClass: identity.artifactClass,
    source: manifest.source, target: identity.target, toolchain: identity.toolchain,
    cargoProfile: identity.cargoProfile, resolvedBuildProfile: identity.resolvedBuildProfile,
    features: identity.features, reviewedEnvironmentInputs: snap.closure.context?.reviewedEnvironmentInputs ?? {},
  });
  if (requestDigest !== snap.fileDigest || !requestDigest.startsWith(located.d32)) {
    fail('passive_capability_request_binding_invalid', snap.fileDigest.slice(0, 12));
  }
  assertSupportedContext(identity, snap.closure.context ?? {}, target);
  const { operatorCommit, sourceControl, configuration, generated } = compareExecutableInputs({
    closure: snap.closure, operatorRoot, artifactClass: identity.artifactClass, buildSource: manifest.source,
    buildRoot: located.buildRepo, plan, deadline, runGit,
  });
  deadline?.check();
  return {
    candidateId: verified.candidateId,
    binarySha256: verified.binarySha256,
    executableInputSha256: identity.executableInputSha256,
    build: { commit: manifest.source?.commit, tree: manifest.source?.tree, state: manifest.source?.state,
      sourceControl, configuration, generated },
    operatorCommit,
  };
}
