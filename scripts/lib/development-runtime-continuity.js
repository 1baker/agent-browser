import { developmentDeadlineChildOptions, developmentDeadline } from './development-runtime-deadline.js';
// Closed, read-only lifecycle observations for the explicit DEV graceful-exit mode.
// Selectors identify the records to preserve; they grant no browser or task rights.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, constants, fstatSync, lstatSync, openSync, readFileSync, readlinkSync, readdirSync, realpathSync } from 'node:fs';
import { dirname, isAbsolute, resolve, sep } from 'node:path';
import { isDeepStrictEqual } from 'node:util';

const fail = (code) => { throw new Error(`development_transition_${code}`); };
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');
const exact = (value, keys) => value && typeof value === 'object' && !Array.isArray(value)
  && Object.keys(value).sort().join() === [...keys].sort().join();

export function validateRetainedContinuity(value, profile) {
  if (typeof profile !== 'string' || resolve(profile) !== profile
      || !exact(value, ['targetIds', 'historyFiles']) || !Array.isArray(value.targetIds)
      || !value.targetIds.length || value.targetIds.length > 64
      || value.targetIds.some((id) => typeof id !== 'string' || !/^[A-Za-z0-9_-]{1,128}$/.test(id))
      || new Set(value.targetIds).size !== value.targetIds.length
      || !Array.isArray(value.historyFiles) || !value.historyFiles.length || value.historyFiles.length > 256) {
    fail('request_invalid');
  }
  const paths = new Set();
  for (const file of value.historyFiles) {
    if (!exact(file, ['path', 'sha256']) || typeof file.path !== 'string' || file.path.includes('\0')
        || !isAbsolute(file.path) || resolve(file.path) !== file.path
        || file.path === profile || file.path.startsWith(profile + sep)
        || typeof file.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(file.sha256)
        || paths.has(file.path)) fail('request_invalid');
    paths.add(file.path);
  }
}

/** Project only the requested live page identities and URL digests, never page text or credentials. */
export function retainedTargetEvidence(targetIds, inventory) {
  if (!Array.isArray(inventory) || inventory.length > 4096) fail('retained_target_unproven');
  return targetIds.map((id) => {
    const matches = inventory.filter((row) => row?.id === id);
    if (matches.length !== 1 || matches[0].type !== 'page' || typeof matches[0].url !== 'string'
        || matches[0].url.length > 65536) fail('retained_target_unproven');
    return { id, type: 'page', urlSha256: sha256(matches[0].url) };
  });
}

function historyMetadata(file, readDigest) {
  // No profile databases, symlink aliases, state imports, SQLite writes or content parsing.
  if (realpathSync(file.path) !== file.path) fail('history_file_unproven');
  const parentMetadata = () => {
    const parent = lstatSync(dirname(file.path), { bigint: true });
    if (!parent.isDirectory()) fail('history_parent_unproven');
    return { device: String(parent.dev), inode: String(parent.ino), uid: String(parent.uid),
      mode: Number(parent.mode & 0o7777n) };
  };
  const parent = parentMetadata();
  // Main-file hashes cannot prove unchanged records with pending WAL contents.
  // Inspect only this fixed sibling's metadata; never open or checkpoint it.
  const assertNoPendingWal = () => {
    let wal;
    try { wal = lstatSync(file.path + '-wal', { bigint: true }); }
    catch (error) { if (error.code === 'ENOENT') return; throw error; }
    const privateParent = parent.uid === String(process.getuid()) && (parent.mode & 0o077) === 0;
    if (!wal.isFile() || wal.uid !== BigInt(process.getuid()) || wal.nlink !== 1n || wal.size !== 0n
        || ((wal.mode & 0o077n) !== 0n && !privateParent)) fail('history_wal_unqualified');
  };
  const fd = openSync(file.path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const before = fstatSync(fd, { bigint: true });
    const privateLeaf = (before.mode & 0o077n) === 0n;
    const privateParent = parent.uid === String(process.getuid()) && (parent.mode & 0o077) === 0;
    if (!before.isFile() || before.uid !== BigInt(process.getuid())
        || (!privateLeaf && (!privateParent || before.nlink !== 1n))
        || before.size > 67108864n) fail('history_file_unproven');
    assertNoPendingWal();
    const digest = readDigest ? sha256(readFileSync(fd)) : file.sha256;
    assertNoPendingWal();
    const after = fstatSync(fd, { bigint: true });
    if (!isDeepStrictEqual(parent, parentMetadata())) fail('history_parent_changed');
    if (before.size !== after.size || before.mtimeNs !== after.mtimeNs || before.ctimeNs !== after.ctimeNs
        || before.nlink !== after.nlink
        || digest !== file.sha256) fail('history_file_changed');
    return { path: file.path, sha256: digest, device: String(before.dev), inode: String(before.ino),
      bytes: String(before.size), mtimeNs: String(before.mtimeNs), ctimeNs: String(before.ctimeNs), parent };
  } finally { closeSync(fd); }
}

// Exactly one GET, fixed loopback path, no redirects/proxies/WebSocket/CDP commands.
// Both sides of that read must identify the original process and its actual listener.
const TARGET_INVENTORY = `
import hashlib, http.client, json, os, re, stat as file_stat, sys, time
browser = json.loads(sys.argv[1])
pid, profile = browser['pid'], browser['profile']
root = '/proc/' + str(pid)
def current():
    assert os.stat(root).st_uid == os.getuid()
    stat = open(root + '/stat').read()
    ticks = stat[stat.rindex(')') + 2:].split()[19]
    boot = open('/proc/sys/kernel/random/boot_id').read().strip()
    assert 'linux:' + boot + ':' + ticks == browser['startToken']
    with open(root + '/exe', 'rb') as image:
        assert hashlib.file_digest(image, 'sha256').hexdigest() == browser['sha256']
    namespace, own_namespace = os.stat(root + '/ns/net'), os.stat('/proc/self/ns/net')
    assert (namespace.st_dev, namespace.st_ino) == (own_namespace.st_dev, own_namespace.st_ino)
    fd = os.open(profile + '/DevToolsActivePort', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd) as active:
        metadata = os.fstat(active.fileno())
        assert file_stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.getuid() and metadata.st_size <= 1024
        lines = active.read(1024).splitlines()
    assert len(lines) == 2 and lines[0].isdigit()
    port = int(lines[0])
    assert 1024 <= port <= 65535 and re.fullmatch(r'/devtools/browser/[A-Za-z0-9-]+', lines[1])
    owned = set()
    for name in os.listdir(root + '/fd'):
        try: owned.add(os.readlink(root + '/fd/' + name))
        except FileNotFoundError: pass
    with open(root + '/net/tcp') as table:
        rows = [line.split() for line in list(table)[1:]]
    listeners = [row for row in rows if row[1] == '0100007F:' + format(port, '04X') and row[3] == '0A']
    assert len(listeners) == 1 and int(listeners[0][7]) == os.getuid()
    inode = listeners[0][9]
    assert 'socket:[' + inode + ']' in owned
    return (port, lines[1], inode)
before = current()
remaining = 2 if sys.argv[2] == 'none' else min(2, (int(sys.argv[2]) - time.time() * 1000) / 1000)
assert remaining > 0, 'selected deadline expired'
connection = http.client.HTTPConnection('127.0.0.1', before[0], timeout=remaining)
try:
    connection.request('GET', '/json/list', headers={'Connection': 'close'})
    response = connection.getresponse()
    assert response.status == 200
    payload = response.read(1048577)
    assert len(payload) <= 1048576
    inventory = json.loads(payload)
    assert isinstance(inventory, list) and len(inventory) <= 4096
    assert current() == before
    print(json.dumps({'inventory': inventory, 'endpoint': {'port': before[0], 'browserPath': before[1], 'inode': before[2]}}))
finally:
    connection.close()
`;

/** Lifecycle-only observation; callers must establish retained custody before and after it. */
export function captureRetainedContinuity(request, readInventory, deadline = null) {
  deadline = developmentDeadline(deadline);
  deadline?.check();
  readInventory ??= (browser) => {
    try {
      return JSON.parse(execFileSync('/usr/bin/python3', ['-I', '-S', '-c', TARGET_INVENTORY,
        JSON.stringify(browser), String(deadline?.childExpiry() ?? 'none')], { encoding: 'utf8', ...developmentDeadlineChildOptions(deadline, 5000), maxBuffer: 1048576,
        stdio: ['ignore', 'pipe', 'pipe'] }));
    } catch (error) {
      deadline?.check();
      fail('retained_target_unproven');
    }
  };
  validateRetainedContinuity(request.continuity, request.retained[0].profile);
  if (realpathSync(request.retained[0].profile) !== request.retained[0].profile) fail('retained_profile_unproven');
  deadline?.check();
  const { inventory, endpoint } = readInventory(request.retained[0]);
  deadline?.check();
  return {
    targets: retainedTargetEvidence(request.continuity.targetIds, inventory), endpoint,
    histories: request.continuity.historyFiles.map((file) => {
      deadline?.check();
      const metadata = historyMetadata(file, true);
      deadline?.check();
      return metadata;
    }),
  };
}

/** Bounded local revalidation during ingress commit: no network or content hashing under flock. */
export function assertRetainedContinuityCurrent(request, evidence) {
  const browser = request.retained[0];
  if (realpathSync(browser.profile) !== browser.profile) fail('retained_profile_unproven');
  const { port, browserPath, inode } = evidence.endpoint ?? {};
  if (!Number.isInteger(port) || port < 1024 || port > 65535 || typeof browserPath !== 'string'
      || !/^\/devtools\/browser\/[A-Za-z0-9-]+$/.test(browserPath)
      || typeof inode !== 'string' || !/^[1-9]\d*$/.test(inode)) fail('retained_target_unproven');
  const marker = openSync(browser.profile + '/DevToolsActivePort', constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = fstatSync(marker);
    if (!stat.isFile() || stat.uid !== process.getuid() || stat.size > 1024
        || readFileSync(marker, 'utf8').trimEnd() !== `${port}\n${browserPath}`) fail('retained_target_unproven');
  } finally { closeSync(marker); }
  const proc = `/proc/${browser.pid}`;
  const rows = readFileSync(`${proc}/net/tcp`, 'utf8').trim().split('\n').slice(1)
    .map((row) => row.trim().split(/\s+/)).filter((row) =>
      row[1] === `0100007F:${port.toString(16).toUpperCase().padStart(4, '0')}` && row[3] === '0A');
  if (rows.length !== 1 || rows[0][7] !== String(process.getuid()) || rows[0][9] !== inode
      || !readdirSync(`${proc}/fd`).some((fd) => {
        try { return readlinkSync(`${proc}/fd/${fd}`) === `socket:[${inode}]`; }
        catch (error) { if (error.code === 'ENOENT') return false; throw error; }
      })) fail('retained_target_unproven');
  for (const file of evidence.histories) {
    const current = historyMetadata(file, false);
    if (!isDeepStrictEqual(current, file)) fail('continuity_changed');
  }
}
