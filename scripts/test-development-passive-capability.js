#!/usr/bin/env node
// Offline synthetic tests for the pre-start passive-capability consumer (#157).
// Real sealing via the existing build executor/adapter with a stubbed compiler; no
// candidate execution, runtime probe, private evidence or real artifact.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative } from 'node:path';
import { createCandidateBuildPlan, executeCandidateBuildPlan } from './lib/candidate-build-executor.js';
import { candidateBuildArtifactPaths, createCandidateBuildFilesystemAdapter } from './lib/candidate-build-filesystem-adapter.js';
import { assertPassiveCapability, PASSIVE_START_V2_SCHEMA } from './lib/development-passive-capability.js';
import { developmentRuntimeDescriptor } from './lib/development-runtime.js';
import { transitionDevelopmentRuntime } from './lib/development-runtime-transition.js';
import { developmentDrainPath } from './lib/development-runtime-drain.js';
import { existsSync } from 'node:fs';

const scratch = mkdtempSync(join(process.env.TMPDIR || tmpdir(), 'passive-capability-'));
const git = (cwd, ...args) => execFileSync('git', ['-C', cwd, ...args], { encoding: 'utf8' }).trim();
let passed = 0;

function write(root, path, body) {
  mkdirSync(dirname(join(root, path)), { recursive: true });
  writeFileSync(join(root, path), body);
}

const RUST = ['cli/src/main.rs', 'cli/src/native/daemon.rs', 'cli/src/native/daemon/passive_start.rs'];
const BASE = ['Cargo.toml', 'Cargo.lock', 'cli/Cargo.toml', 'package.json', 'packages/dashboard/package.json'];

/** A committed repo with a real sealed candidate; returns the request the transition would carry. */
async function sealedRepo(name, { marker = true, compiled = RUST, production = false, target = 'x86_64-unknown-linux-gnu',
  features = [], envInputs = {}, gitInputs = false, outputDirectoryConfig = false, sourceOverride = null,
  generatedCdp = false, generatedCdpMissingInput = null,
  generatedCrate = 'agent-browser-cdp-0123456789abcdef' } = {}) {
  const root = join(scratch, name);
  write(root, 'Cargo.toml', '[workspace]\n');
  write(root, 'Cargo.lock', '# lock\n');
  write(root, 'cli/Cargo.toml', '[package]\nname = "agent-browser"\n');
  write(root, 'cli/src/main.rs', 'mod native;\nfn main() {}\n');
  write(root, 'cli/src/native/daemon.rs', 'mod passive_start;\n');
  write(root, 'cli/src/native/daemon/passive_start.rs',
    marker ? `const S: &str = "${PASSIVE_START_V2_SCHEMA}";\n` : 'const S: &str = "v1";\n');
  write(root, 'package.json', '{"version":"0.28.0"}\n');
  write(root, 'packages/dashboard/package.json', '{"version":"0.28.0"}\n');
  if (outputDirectoryConfig) write(root, '.cargo/config.toml', '[build]\ntarget-dir = "cli/target"\n');
  const generatorInputs = ['crates/agent-browser-cdp/build.rs',
    'crates/agent-browser-cdp/cdp-protocol/browser_protocol.json',
    'crates/agent-browser-cdp/cdp-protocol/js_protocol.json'];
  if (generatedCdp) {
    write(root, generatorInputs[0], 'fn main() {}\n');
    write(root, generatorInputs[1], '{"domains":[]}\n');
    write(root, generatorInputs[2], '{"domains":[]}\n');
  }
  if (production) {
    write(root, 'packages/dashboard/out/index.html', '<html>dashboard</html>\n');
    write(root, 'cli/assets/embedded.txt', 'asset\n');
  }
  write(root, '.gitignore', 'cli/target/\n');
  git(root, 'init', '-q');
  git(root, '-c', 'user.email=t@t', '-c', 'user.name=t', 'add', '-A');
  git(root, '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'fixture');
  const source = sourceOverride ?? (outputDirectoryConfig || generatedCdp ? {
    commit: git(root, 'rev-parse', 'HEAD'),
    tree: createHash('sha256').update(execFileSync('git', ['-C', root, 'cat-file', 'tree', 'HEAD^{tree}'])).digest('hex'),
    state: 'clean',
  } : { commit: 'a'.repeat(40), tree: 'b'.repeat(64), state: 'clean' });
  const plan = createCandidateBuildPlan({
    repoRoot: root, artifactClass: production ? 'production_shaped' : 'fast_iteration', apply: true,
    source,
    target, toolchain: 'rustc 1.90.0', features, reviewedEnvironmentInputs: envInputs,
  });
  const generatedPath = join(plan.outputDirectory, plan.target, plan.cargoProfile,
    'build', generatedCrate, 'out', 'cdp_generated.rs');
  const runner = async (command) => {
    if (command.program !== 'scripts/ci/cargo-safe.sh') return;
    const paths = candidateBuildArtifactPaths(plan);
    mkdirSync(dirname(paths.binary), { recursive: true });
    writeFileSync(paths.binary, `candidate-binary-${name}`);
    const branch = git(root, 'symbolic-ref', 'HEAD').replace(/^refs\//, '.git/refs/');
    const extra = [...(production ? ['cli/assets/embedded.txt'] : []), ...(gitInputs ? ['.git/HEAD', branch] : [])];
    if (generatedCdp) {
      write(root, relative(root, generatedPath), '// synthetic generated Rust\n');
      extra.push(relative(root, generatedPath), ...generatorInputs.filter((path) => path !== generatedCdpMissingInput));
    }
    writeFileSync(paths.depInfo, `${paths.binary}: ${[...compiled, ...BASE, ...extra].join(' ')}\n`);
  };
  const result = await executeCandidateBuildPlan(plan, createCandidateBuildFilesystemAdapter({
    repoRoot: root, commandRunner: runner, clock: () => '2026-11-11T00:00:00Z', operationIdFactory: () => `op-${name}`,
  }));
  assert.equal(result.outcome, 'artifact_sealed');
  const { binaryPath, binarySha256 } = result.candidate;
  return { root, plan, generatedPath, request: { candidateBinary: binaryPath, candidateSha256: binarySha256 } };
}

function refuses(fn, code, label) {
  assert.throws(fn, (error) => error.code === code || String(error.message).startsWith(code), label);
  passed += 1;
}

try {
  // 1. Positive: sealed records verify, inputs equal, v2 declared; both provenance identities kept.
  const good = await sealedRepo('good');
  const proof = assertPassiveCapability({ request: good.request, operatorRoot: good.root });
  assert.equal(proof.binarySha256, good.request.candidateSha256);
  assert.equal(proof.build.commit, 'a'.repeat(40));
  assert.equal(proof.operatorCommit, git(good.root, 'rev-parse', 'HEAD'));
  passed += 1;

  // Selected entry expiry must win even before invalid candidate input is inspected.
  assert.throws(() => assertPassiveCapability({ request: {}, operatorRoot: good.root,
    deadline: { expiresAt: Date.now() - 1 },
    runGit: () => assert.fail('expired entry launched Git') }), /selected_deadline_expired/);
  passed++;

  const deadlineNested = await sealedRepo('deadline-nested', { outputDirectoryConfig: true, generatedCdp: true });
  let clock = Date.now();
  const deadline = { expiresAt: clock + 10000, now: () => clock };
  const observedTimeouts = [];
  const selectedProof = assertPassiveCapability({ request: deadlineNested.request, operatorRoot: deadlineNested.root, deadline,
    runGit: (program, args, options) => {
      observedTimeouts.push(options.timeout);
      return execFileSync(program, args, options);
    } });
  assert.equal(selectedProof.binarySha256, deadlineNested.request.candidateSha256);
  assert(observedTimeouts.length > 5);
  assert(observedTimeouts.every((ms) => ms > 0 && ms <= 10000 && ms < 60000));
  passed++;
  // Expiry inside the original-build Source lookup cannot be hidden by its catch.
  let nestedObserved = false;
  assert.throws(() => assertPassiveCapability({ request: deadlineNested.request, operatorRoot: deadlineNested.root, deadline,
    runGit: (program, args, options) => {
      const result = execFileSync(program, args, options);
      if (args.some((arg) => /^[a-f0-9]{40}\^\{commit\}$/.test(arg))) {
        nestedObserved = true;
        clock += 10001;
      }
      return result;
    } }), /selected_deadline_expired/);
  assert(nestedObserved);
  passed++;

  // 2. The request's sha must match the sealed binary.
  refuses(() => assertPassiveCapability({ request: { ...good.request, candidateSha256: 'f'.repeat(64) }, operatorRoot: good.root }),
    'passive_capability_binary_mismatch', 'wrong sha');

  // 3. A binary outside the sealed layout, and a symlink to the sealed binary, are refused.
  writeFileSync(join(scratch, 'loose-binary'), 'x');
  refuses(() => assertPassiveCapability({ request: { ...good.request, candidateBinary: join(scratch, 'loose-binary') }, operatorRoot: good.root }),
    'passive_capability_candidate_location_invalid', 'outside layout');
  symlinkSync(good.request.candidateBinary, join(scratch, 'link-binary'));
  refuses(() => assertPassiveCapability({ request: { ...good.request, candidateBinary: join(scratch, 'link-binary') }, operatorRoot: good.root }),
    'passive_capability_candidate_location_invalid', 'symlink');

  // 4. Operator Source drift: a changed compiled input, then a dirty committed input.
  const operator = join(scratch, 'operator');
  cpSync(good.root, operator, { recursive: true });
  writeFileSync(join(operator, 'cli/src/main.rs'), 'mod native;\nfn main() { changed(); }\n');
  refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: operator }),
    'passive_capability_input_mismatch', 'changed input');
  const original = readFileSync(join(good.root, 'cli/src/main.rs'));
  writeFileSync(join(good.root, 'cli/src/main.rs'), original); // unchanged bytes, still clean
  // Committed bytes, not git status: a skip-worktree edit hides from status but not from HEAD.
  const hidden = join(scratch, 'hidden');
  cpSync(good.root, hidden, { recursive: true });
  git(hidden, 'update-index', '--skip-worktree', 'cli/src/main.rs');
  writeFileSync(join(hidden, 'cli/src/main.rs'), 'mod native;\nfn main() { hidden(); }\n');
  git(hidden, '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'noop', '--allow-empty');
  assert.equal(git(hidden, 'status', '--porcelain'), '', 'status hides the skip-worktree edit');
  refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: hidden }),
    'passive_capability_input_mismatch', 'skip-worktree edit');
  // Working tree matches the build but HEAD does not: the recorded commit would be untruthful.
  const uncommitted = join(scratch, 'uncommitted');
  cpSync(good.root, uncommitted, { recursive: true });
  writeFileSync(join(uncommitted, 'cli/src/main.rs'), 'mod native;\nfn main() { other(); }\n');
  git(uncommitted, '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qam', 'diverge');
  writeFileSync(join(uncommitted, 'cli/src/main.rs'), original);
  refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: uncommitted }),
    'passive_capability_operator_commit_mismatch', 'HEAD differs from compared bytes');

  // 5. Missing operator input.
  const missing = join(scratch, 'missing');
  cpSync(good.root, missing, { recursive: true });
  rmSync(join(missing, 'cli/src/native/daemon.rs'));
  refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: missing }),
    'passive_capability_input_missing', 'missing input');

  // 6. Tampered sealed records are refused by the reused adapter verification.
  const tampered = await sealedRepo('tampered');
  writeFileSync(tampered.request.candidateBinary, 'swapped');
  refuses(() => assertPassiveCapability({ request: tampered.request, operatorRoot: tampered.root }),
    'passive_capability_seal_invalid', 'tampered binary');
  const closureTamper = await sealedRepo('closure-tamper');
  const closurePath = join(dirname(closureTamper.request.candidateBinary), 'executable-input-closure.json');
  const closure = JSON.parse(readFileSync(closurePath, 'utf8'));
  closure.inputs.pop();
  writeFileSync(closurePath, JSON.stringify(closure));
  refuses(() => assertPassiveCapability({ request: closureTamper.request, operatorRoot: closureTamper.root }),
    'passive_capability_seal_invalid', 'tampered closure');

  // 7. Missing completion receipt.
  const noReceipt = await sealedRepo('no-receipt');
  const completed = join(noReceipt.root, 'cli/target/candidate-build-state/completed');
  renameSync(completed, completed + '.gone');
  refuses(() => assertPassiveCapability({ request: noReceipt.request, operatorRoot: noReceipt.root }),
    'passive_capability_completion_missing', 'no completion');

  // 8. v2 support absent: passive_start.rs not compiled, or Source lacks the v2 schema.
  const notCompiled = await sealedRepo('not-compiled', { compiled: ['cli/src/main.rs', 'cli/src/native/daemon.rs'] });
  refuses(() => assertPassiveCapability({ request: notCompiled.request, operatorRoot: notCompiled.root }),
    'passive_capability_v2_absent', 'not compiled');
  const noMarker = await sealedRepo('no-marker', { marker: false });
  refuses(() => assertPassiveCapability({ request: noMarker.request, operatorRoot: noMarker.root }),
    'passive_capability_v2_absent', 'no v2 marker');

  // 9. Production build: an extra file in the embedded dashboard directory is an input change.
  const prod = await sealedRepo('prod', { production: true });
  assertPassiveCapability({ request: prod.request, operatorRoot: prod.root });
  passed += 1;
  write(prod.root, 'packages/dashboard/out/extra.js', 'new();\n');
  refuses(() => assertPassiveCapability({ request: prod.request, operatorRoot: prod.root }),
    'passive_capability_input_extra', 'extra dashboard file');

  // 10. Supported native context only (target, features, reviewed environment).
  for (const [label, opts] of [['windows target', { target: 'x86_64-pc-windows-msvc' }],
    ['feature', { features: ['experimental'] }], ['rustflags', { envInputs: { RUSTFLAGS: 'e'.repeat(64) } }]]) {
    const repo = await sealedRepo('ctx-' + label.replace(' ', '-'), opts);
    refuses(() => assertPassiveCapability({ request: repo.request, operatorRoot: repo.root }),
      'passive_capability_context_unsupported', label);
  }

  // The incumbent's explicit offline/no-cache/no-fast-linker context is supported.
  const publicBuildEnvironment = Object.fromEntries([
    ['AGENT_BROWSER_CARGO_CACHE', 'off'], ['AGENT_BROWSER_CARGO_FAST_LINKER', 'off'],
    ['CARGO_NET_OFFLINE', 'true'],
  ].map(([name, value]) => [name, createHash('sha256').update(value).digest('hex')]));
  const offline = await sealedRepo('offline-build', { envInputs: publicBuildEnvironment });
  assertPassiveCapability({ request: offline.request, operatorRoot: offline.root });
  passed += 1;
  const alteredEnvironment = await sealedRepo('altered-environment', {
    envInputs: { CARGO_NET_OFFLINE: createHash('sha256').update('false').digest('hex') },
  });
  refuses(() => assertPassiveCapability({ request: alteredEnvironment.request, operatorRoot: alteredEnvironment.root }),
    'passive_capability_context_unsupported', 'changed reviewed build value');

  // 11. Newly committed build configuration absent from the sealed closure.
  const config = join(scratch, 'config');
  cpSync(good.root, config, { recursive: true });
  write(config, '.cargo/config.toml', '[build]\nrustflags = ["-Ctarget-cpu=native"]\n');
  git(config, '-c', 'user.email=t@t', '-c', 'user.name=t', 'add', '-A');
  git(config, '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'config');
  refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: config }),
    'passive_capability_input_unsealed', 'new .cargo/config.toml');

  // Configuration on disk is relevant even when Git does not track it or ignores it.
  for (const [name, path] of [['cargo', '.cargo/config.toml'], ['cargo-legacy', '.cargo/config'],
    ['toolchain', 'rust-toolchain.toml'], ['toolchain-legacy', 'rust-toolchain']]) {
    const untracked = join(scratch, 'untracked-' + name);
    cpSync(good.root, untracked, { recursive: true });
    write(untracked, '.git/info/exclude', '.cargo/\nrust-toolchain*\n');
    write(untracked, path, name.startsWith('cargo') ? '[build]\nrustflags = ["--cfg=changed"]\n' : '[toolchain]\nchannel = "nightly"\n');
    refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: untracked }),
      'passive_capability_input_unsealed', 'untracked or ignored ' + path);
  }

  // The original clean build proves this exact output-location-only configuration.
  const locationConfig = await sealedRepo('output-directory-config', { outputDirectoryConfig: true });
  const locationProof = assertPassiveCapability({ request: locationConfig.request, operatorRoot: locationConfig.root });
  assert.equal(locationProof.build.configuration['.cargo/config.toml'],
    'b8dd15e21c8806fea2f61b457016d4e8a8a6154c9b3ff8823c9ccff8f54ee5f3');
  assert.equal(locationProof.build.commit, locationConfig.plan.source.commit);
  passed += 1;
  const changedLocationConfig = join(scratch, 'changed-location-config');
  cpSync(locationConfig.root, changedLocationConfig, { recursive: true });
  write(changedLocationConfig, '.cargo/config.toml', '[build]\nrustflags = ["--cfg=changed"]\n');
  refuses(() => assertPassiveCapability({ request: locationConfig.request, operatorRoot: changedLocationConfig }),
    'passive_capability_input_unsealed', 'changed output-only configuration');
  const unprovenLocationConfig = await sealedRepo('unproven-location-config', {
    outputDirectoryConfig: true, sourceOverride: { commit: 'a'.repeat(40), tree: 'b'.repeat(64), state: 'clean' },
  });
  refuses(() => assertPassiveCapability({ request: unprovenLocationConfig.request, operatorRoot: unprovenLocationConfig.root }),
    'passive_capability_input_unsealed', 'missing original build Source proof');
  const untrackedLocationConfig = join(scratch, 'untracked-location-config');
  cpSync(good.root, untrackedLocationConfig, { recursive: true });
  write(untrackedLocationConfig, '.cargo/config.toml', '[build]\ntarget-dir = "cli/target"\n');
  refuses(() => assertPassiveCapability({ request: good.request, operatorRoot: untrackedLocationConfig }),
    'passive_capability_input_unsealed', 'output-only configuration must be committed');

  // Cargo's exact generated CDP Rust output binds its sealed generator and both inputs.
  const generated = await sealedRepo('generated-cdp', { generatedCdp: true });
  const generatedOperator = join(scratch, 'generated-operator');
  cpSync(generated.root, generatedOperator, { recursive: true,
    filter: (path) => path !== join(generated.root, 'cli/target') });
  const generatedProof = assertPassiveCapability({ request: generated.request, operatorRoot: generatedOperator });
  assert.equal(generatedProof.build.generated[relative(generated.root, generated.generatedPath)],
    createHash('sha256').update('// synthetic generated Rust\n').digest('hex'));
  assert.ok(!existsSync(join(generatedOperator, relative(generated.root, generated.generatedPath))));
  passed += 1;
  const changedProtocol = join(scratch, 'changed-generated-protocol');
  cpSync(generatedOperator, changedProtocol, { recursive: true });
  write(changedProtocol, 'crates/agent-browser-cdp/cdp-protocol/js_protocol.json', '{"domains":[{}]}\n');
  refuses(() => assertPassiveCapability({ request: generated.request, operatorRoot: changedProtocol }),
    'passive_capability_input_mismatch', 'changed generator input');
  writeFileSync(generated.generatedPath, '// changed after sealing\n');
  refuses(() => assertPassiveCapability({ request: generated.request, operatorRoot: generatedOperator }),
    'passive_capability_input_mismatch', 'changed generated bytes');
  const missingRecipe = await sealedRepo('generated-missing-recipe', {
    generatedCdp: true, generatedCdpMissingInput: 'crates/agent-browser-cdp/cdp-protocol/js_protocol.json',
  });
  refuses(() => assertPassiveCapability({ request: missingRecipe.request, operatorRoot: missingRecipe.root }),
    'passive_capability_generated_input_unqualified', 'generator input absent from seal');
  const unknownGenerated = await sealedRepo('unknown-generated-crate', {
    generatedCdp: true, generatedCrate: 'unqualified-crate-0123456789abcdef',
  });
  refuses(() => assertPassiveCapability({ request: unknownGenerated.request, operatorRoot: unknownGenerated.root }),
    'passive_capability_operator_input_untracked', 'unknown generated crate');

  // 12. Complete request binding: a renamed completion with a consistent but foreign digest is refused.
  const rebound = await sealedRepo('rebound');
  const doneDir = join(rebound.root, 'cli/target/candidate-build-state/completed');
  const forged = rebound.plan.requestDigest.slice(0, 32) + 'f'.repeat(32);
  const receipt = JSON.parse(readFileSync(join(doneDir, rebound.plan.requestDigest + '.json'), 'utf8'));
  rmSync(join(doneDir, rebound.plan.requestDigest + '.json'));
  writeFileSync(join(doneDir, forged + '.json'), JSON.stringify({ ...receipt, requestDigest: forged }));
  refuses(() => assertPassiveCapability({ request: rebound.request, operatorRoot: rebound.root }),
    'passive_capability_request_binding_invalid', 'forged request digest');

  // 13. A closure from another sealed build swapped into this seal is refused (one verified snapshot).
  const v1 = await sealedRepo('swap-v1', { marker: false });
  const v2 = await sealedRepo('swap-v2');
  cpSync(join(dirname(v2.request.candidateBinary), 'executable-input-closure.json'),
    join(dirname(v1.request.candidateBinary), 'executable-input-closure.json'));
  refuses(() => assertPassiveCapability({ request: v1.request, operatorRoot: v2.root }),
    'passive_capability_seal_invalid', 'swapped closure');

  // 14. Real layout: Cargo records .git/HEAD and the branch ref; an advanced ref is build provenance, not an input change.
  const layout = await sealedRepo('git-layout', { gitInputs: true });
  git(layout.root, '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'advance', '--allow-empty');
  const real = assertPassiveCapability({ request: layout.request, operatorRoot: layout.root });
  assert.ok(Object.keys(real.build.sourceControl).includes('.git/HEAD'));
  assert.equal(real.operatorCommit, git(layout.root, 'rev-parse', 'HEAD'));
  passed += 1;

  // 15. Normal entry: a capability refusal precedes the journal, drain, client stop and retirement.
  const env = { PATH: '/usr/bin:/bin', AGENT_BROWSER_DEV_USER_HOME: join(scratch, 'home'),
    AGENT_BROWSER_DEV_RUNTIME_DIR: join(scratch, 'run'), AGENT_BROWSER_DEV_OPERATOR_USER: 'fixture',
    AGENT_BROWSER_DEV_BROWSER_EXECUTABLE: '/bin/true', AGENT_BROWSER_DEV_SKIP_SYSTEMD: '1' };
  const descriptor = developmentRuntimeDescriptor(env);
  const calls = [];
  const effects = Object.fromEntries(['assertOriginal', 'pinStartPlan', 'validateCandidate', 'stopClients',
    'retireOriginal', 'assertRetired', 'assertRetained', 'reloadUnits', 'startHost', 'assertStartable',
    'waitForRetiredStreamPorts', 'assertSuccessorPassive'].map((key) => [key, () => { calls.push(key); }]));
  effects.withLegacyWriterExclusion = (_, __, operation) => operation(() => {});
  effects.assertPassiveStartupSupported = (selected) => assertPassiveCapability({ request: selected, operatorRoot: good.root });
  const sha = 'f'.repeat(64); // not the sealed binary's digest
  const request = { schemaVersion: 'agent-browser.dev-retained-transition.v1', transactionId: 'capability-refusal',
    candidateBinary: good.request.candidateBinary, candidateSha256: sha,
    candidateGenerationId: `0.28.0-${sha.slice(0, 12)}`, expectedGenerationId: 'old-generation',
    expectedHostSourceCommit: 'b'.repeat(40),
    host: { pid: 42, startToken: 'linux:00000000-0000-0000-0000-000000000000:42', sha256: 'b'.repeat(64) },
    retained: [{ pid: 43, startToken: 'linux:00000000-0000-0000-0000-000000000000:43',
      sha256: 'c'.repeat(64), profile: join(scratch, 'owned-profile') }] };
  refuses(() => transitionDevelopmentRuntime({ request, env, effects, deadline: { expiresAt: Date.now() + 30000 } }),
    'passive_capability_binary_mismatch', 'normal entry');
  assert.deepEqual(calls, ['assertOriginal'], 'nothing after the gate ran');
  assert.ok(!existsSync(developmentDrainPath(descriptor)), 'no drain');
  assert.ok(!existsSync(join(descriptor.stateDir, 'runtime-adoption', 'dev-transitions', 'capability-refusal')), 'no journal');

  // Positive normal entry reaches the next pre-effect step through the real helper.
  calls.length = 0;
  effects.pinStartPlan = () => { calls.push('pinStartPlan'); throw new Error('fixture_next_pre_effect'); };
  assert.throws(() => transitionDevelopmentRuntime({
    request: { ...request, transactionId: 'capability-positive', candidateSha256: good.request.candidateSha256,
      candidateGenerationId: `0.28.0-${good.request.candidateSha256.slice(0, 12)}` }, env, effects, deadline: { expiresAt: Date.now() + 30000 },
  }), /fixture_next_pre_effect/);
  assert.deepEqual(calls, ['assertOriginal', 'pinStartPlan']);
  assert.ok(!existsSync(developmentDrainPath(descriptor)), 'positive control writes no drain');
  assert.ok(!existsSync(join(descriptor.stateDir, 'runtime-adoption', 'dev-transitions', 'capability-positive')), 'no journal');
  passed += 1;

  console.log(`${passed} passive-capability cases passed; no candidate execution or runtime operation.`);
} finally {
  rmSync(scratch, { recursive: true, force: true });
}
