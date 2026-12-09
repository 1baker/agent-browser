#!/usr/bin/env node

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const fixture = mkdtempSync(join(tmpdir(), 'agent-browser-rdp-port-'));
const scripts = join(fixture, 'scripts');
const bin = join(fixture, 'bin');
const ini = join(fixture, 'xrdp.ini');
const records = join(fixture, 'records.json');
const secretFile = join(fixture, 'guacamole.env');
const sync = 'scripts/sync-rdp-guac-route-specific-user-pool.sh';

try {
  mkdirSync(bin);
  mkdirSync(scripts);
  cpSync('scripts/lib', join(scripts, 'lib'), { recursive: true });
  cpSync('scripts/smoke-rdp-guac-route-pool-readiness.js', join(scripts, 'smoke-rdp-guac-route-pool-readiness.js'));
  writeFileSync(join(fixture, 'package.json'), '{"type":"module"}');
  writeFileSync(secretFile, '');
  writeFileSync(join(scripts, 'inspect-rdp-route-displays.js'), 'console.log("{}");');
  writeFileSync(ini, '[Other]\nport=1234\n[Globals]\nport = 3390 ; local RDP\n');
  writeFileSync(records, JSON.stringify([
    { connectionId: '1', connectionName: 'Agent Browser RDP Route A', protocol: 'rdp', parentId: null, hostname: 'host.docker.internal', port: '3389', username: 'fixture-a' },
    { connectionId: '2', connectionName: 'Agent Browser RDP Route B', protocol: 'rdp', parentId: null, hostname: 'remote.example', port: '3389', username: 'fixture-b' },
    { connectionId: '3', connectionName: 'Agent Browser RDP Route B', protocol: 'rdp', parentId: 9, hostname: 'host.docker.internal', port: '3389', username: 'nested' },
    { connectionId: '4', connectionName: 'Unmanaged RDP', protocol: 'rdp', parentId: null, hostname: 'host.docker.internal', port: '3389', username: 'unmanaged' },
    { connectionId: '5', connectionName: 'Agent Browser RDP Existing User Route A', protocol: 'rdp', parentId: null, hostname: 'host.docker.internal', port: null, username: 'legacy' },
  ]));
  writeFileSync(join(bin, 'docker'), `#!/usr/bin/env bash
set -eu
case "$*" in
  "inspect -f {{.State.Running}} agent-browser-guacamole-postgres") echo true ;;
  "inspect agent-browser-guacamole-postgres") exit 1 ;;
  *'as "connectionName"'*) cat "$FIXTURE_RECORDS" ;;
  "compose --env-file $AGENT_BROWSER_GUACAMOLE_SECRET_FILE exec -T postgres psql -X -qAt -U guacamole_user -d guacamole_db -v ON_ERROR_STOP=1")
    exec "${process.execPath}" "${fixture}/fixture-postgres.js" ;;
  *) exit 1 ;;
esac
`, { mode: 0o755 });
  writeFileSync(join(fixture, 'fixture-postgres.js'), String.raw`
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
const sql = readFileSync(0, 'utf8');
// Check the submitted query and simulate its result in a disposable JSON file.
const names = /c.connection_name IN \(([^)]+)\)/.exec(sql)[1].split(', ').map((name) => name.slice(1, -1));
assert.deepEqual(names, ['Agent Browser RDP Existing User Route A', 'Agent Browser RDP Existing User Route B', 'Agent Browser RDP Route A', 'Agent Browser RDP Route B']);
assert.match(sql, /WHERE c.protocol = 'rdp'/);
assert.match(sql, /AND c.parent_id IS NULL/);
assert.match(sql, /AND host.parameter_value = 'host.docker.internal'/);
const port = /'(\d+)' AS new_port/.exec(sql)[1];
const apply = sql.startsWith('BEGIN;');
assert.doesNotMatch(sql, /DELETE|TRUNCATE|guacamole_connection_permission|guacamole_sharing_profile/);
if (apply) {
  assert.deepEqual(sql.match(/INSERT INTO .+/g), [
    'INSERT INTO guacamole_connection_parameter (connection_id, parameter_name, parameter_value)',
  ]);
  assert.deepEqual(sql.match(/SET parameter_value = .+/g), ['SET parameter_value = EXCLUDED.parameter_value']);
  assert.match(sql, /SELECT connection_id, 'port', new_port FROM candidates/);
  assert.match(sql, /JOIN changed USING \(connection_id\);\s*COMMIT;/);
} else {
  assert.doesNotMatch(sql, /INSERT|UPDATE|LOCK|COMMIT/);
}
const path = process.env.FIXTURE_RECORDS;
const rows = JSON.parse(readFileSync(path, 'utf8'));
const diff = [];
for (const row of rows) {
  const oldPort = row.port || '3389';
  if (row.protocol !== 'rdp' || row.parentId !== null || row.hostname !== 'host.docker.internal' ||
      !names.includes(row.connectionName) || oldPort === port) continue;
  diff.push({ connectionId: Number(row.connectionId), oldPort, newPort: port });
  if (apply) row.port = port;
}
if (apply) writeFileSync(path, JSON.stringify(rows));
console.log(JSON.stringify(diff));
`);
  const env = {
    PATH: `${bin}:/usr/bin:/bin`,
    HOME: process.env.HOME,
    AGENT_BROWSER_HOME: fixture,
    AGENT_BROWSER_GUACAMOLE_DIR: fixture,
    AGENT_BROWSER_GUACAMOLE_SECRET_FILE: secretFile,
    AGENT_BROWSER_XRDP_CONFIG: ini,
    FIXTURE_RECORDS: records,
  };
  const repair = (...args) => {
    const result = spawnSync('bash', [sync, '--repair-port', ...args], { env, encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return JSON.parse(result.stdout);
  };
  const doctor = () => {
    const result = spawnSync(process.execPath, [join(scripts, 'smoke-rdp-guac-route-pool-readiness.js'), '--report-only'], { env, encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return JSON.parse(result.stdout).readiness.components.find((check) =>
      check.component === 'rdp_backend_port_matches_xrdp');
  };

  const mismatch = doctor();
  assert.equal(mismatch?.status, 'failed');
  assert.match(mismatch.evidence, /connection 1.*3389.*3390/);
  assert.match(mismatch.evidence, /connection 5.*3389.*3390/);
  assert.doesNotMatch(mismatch.evidence, /connection [234]/);
  const before = readFileSync(records, 'utf8');
  const expected = [1, 5].map((connectionId) => ({ connectionId, oldPort: '3389', newPort: '3390' }));
  assert.deepEqual(repair(), expected);
  assert.equal(readFileSync(records, 'utf8'), before);
  assert.deepEqual(repair('--apply'), expected);
  assert.deepEqual(JSON.parse(readFileSync(records, 'utf8')), JSON.parse(before).map((row) =>
    ['1', '5'].includes(row.connectionId) ? { ...row, port: '3390' } : row));
  assert.equal(doctor()?.status, 'ready');
  assert.deepEqual(repair(), []);
  assert.deepEqual(repair('--apply'), []);

  for (const invalidConfig of ['[Other]\nport=3390\n', '[Globals]\nport=65536\n']) {
    writeFileSync(ini, invalidConfig);
    assert.match(doctor()?.evidence, /connection 1.*3390.*3389/);
  }
  rmSync(ini);
  assert.match(doctor()?.evidence, /connection 1.*3390.*3389/);
  console.log('XRDP port discovery, doctor and port-only repair fixtures passed');
} finally {
  rmSync(fixture, { recursive: true, force: true });
}
