#!/usr/bin/env python3
"""Public receiver checks. Pinned Node, no Internet, no subprocess/private IO in subject."""
import argparse
import ctypes
from datetime import datetime, timezone
import errno
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
NODE_SHA = 'e32e2d16081cf644f88392934288086e7662529d0d43277c34f7aad2207cfafb'
GOLDEN = 'scripts/fixtures/authelia-private-pipe-v1.json'
OWN = ['packages/client/src/authelia-private-owner-channel.js',
       'packages/client/src/authelia-private-owner-worker.js',
       'packages/client/src/authelia-private-receiver.js',
       'packages/client/src/authelia-private-host-entry.js',
       'scripts/test-authelia-private-receiver.js', 'scripts/test-authelia-private-receiver.py',
       GOLDEN, 'docs/dev/contracts/authelia-private-receiver.v1.md']


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def pins(*, emit_golden=False):
    return {name: None if emit_golden and name == GOLDEN and not (ROOT / name).exists()
            else digest(ROOT / name) for name in OWN}


def guard():
    if platform.machine() != 'x86_64':
        raise SystemExit('Unsupported public-test isolation')
    class Filter(ctypes.Structure):
        _fields_ = [('code', ctypes.c_ushort), ('jt', ctypes.c_ubyte),
                    ('jf', ctypes.c_ubyte), ('k', ctypes.c_uint)]
    class Program(ctypes.Structure):
        _fields_ = [('length', ctypes.c_ushort), ('filter', ctypes.POINTER(Filter))]
    # Deny new INET/INET6 sockets in this process and descendants, retaining UID.
    values = [(0x20, 0, 0, 4), (0x15, 1, 0, 0xC000003E), (0x06, 0, 0, 0x80000000),
              (0x20, 0, 0, 0), (0x15, 0, 4, 41), (0x20, 0, 0, 16),
              (0x15, 1, 0, socket.AF_INET), (0x15, 0, 1, socket.AF_INET6),
              (0x06, 0, 0, 0x00050000 | errno.EPERM), (0x06, 0, 0, 0x7FFF0000)]
    filters = (Filter * len(values))(*(Filter(*v) for v in values))
    program = Program(len(filters), filters)
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(38, 1, 0, 0, 0) or libc.prctl(22, 2, ctypes.byref(program), 0, 0):
        raise SystemExit('Public-test network isolation unavailable')
    for family in (socket.AF_INET, socket.AF_INET6):
        try:
            channel = socket.socket(family, socket.SOCK_STREAM)
        except OSError as error:
            if error.errno != errno.EPERM:
                raise SystemExit('Unexpected isolation result')
        else:
            channel.close()
            raise SystemExit('Network isolation failed')


def spec_golden():
    # Independent worked example in the wire specification's field order.
    texts = ['authelia-native-private-pipe/v1', 'a' * 64, 'b' * 64,
             'PUBLIC-original-deadline', 'c' * 64, 'host-to-native']
    header = b''.join(struct.pack('>I', len(s.encode())) + s.encode() for s in texts)
    header += struct.pack('>QQ', 1, 0)
    header += struct.pack('>I', len(b'VALIDATE')) + b'VALIDATE' + struct.pack('>Q', 6)
    return struct.pack('>I', len(header)) + header + b'PUBLIC'


def main():
    args = argparse.ArgumentParser()
    args.add_argument('--evidence-dir', type=Path)
    args.add_argument('--emit-golden', action='store_true')
    args.add_argument('--guard-run', action='store_true', help=argparse.SUPPRESS)
    options = args.parse_args()
    node_on_path = shutil.which('node')
    if node_on_path is None:
        raise SystemExit('Pinned Node is required on PATH')
    node = Path(node_on_path).resolve()
    if digest(node) != NODE_SHA:
        raise SystemExit('Pinned Node changed')
    if options.guard_run:
        guard()
        command = [str(node), '--permission', '--allow-fs-read=' + str(ROOT),
                   str(ROOT / 'scripts/test-authelia-private-receiver.js')]
        if options.emit_golden:
            command += ['--emit-golden']
        os.execve(str(node), command, {'PATH': '/usr/bin:/bin', 'LANG': 'C'})
    if options.evidence_dir is None:
        args.error('--evidence-dir is required')
    options.evidence_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    before = pins(emit_golden=options.emit_golden)
    started = datetime.now(timezone.utc).isoformat()
    command = [sys.executable, '-I', str(Path(__file__).resolve()), '--guard-run']
    if options.emit_golden:
        command += ['--emit-golden']
    node_directory = str(Path(node_on_path).absolute().parent)
    test_path = os.pathsep.join((node_directory, '/usr/bin', '/bin'))
    run = subprocess.run(command, cwd=ROOT, env={'PATH': test_path, 'LANG': 'C'},
                         capture_output=True, text=True, timeout=15)
    after = pins(emit_golden=options.emit_golden)
    receipt = {'started_at': started, 'finished_at': datetime.now(timezone.utc).isoformat(),
               'scope': 'SOURCE_PUBLIC_PRIVATE_RECEIVER', 'node_sha256': NODE_SHA,
               'before': before, 'after': after, 'pins_unchanged': before == after,
               'exit_code': run.returncode, 'mode': 'emit' if options.emit_golden else 'test'}
    with (options.evidence_dir / 'invocations.jsonl').open('a') as stream:
        stream.write(json.dumps(receipt, sort_keys=True) + '\n')
    with (options.evidence_dir / 'tests.log').open('a') as stream:
        stream.write(started + '\n' + run.stdout + run.stderr + '\n')
    if before != after or run.returncode:
        print(run.stdout + run.stderr, end='')
        raise SystemExit(run.returncode or 99)
    if options.emit_golden:
        golden = json.loads(next(line for line in run.stdout.splitlines() if line.startswith('{')))
        expected = spec_golden()
        assert bytes.fromhex(golden['frameHex']) == expected, 'independent Python wire mismatch'
        assert golden['frameSha256'] == hashlib.sha256(expected).hexdigest()
        target = ROOT / GOLDEN
        if target.exists():
            raise SystemExit('Golden already exists; never overwrite a retained fixture')
        target.parent.mkdir(exist_ok=True)
        target.write_text(json.dumps(golden, indent=2) + '\n')
        print('Actual JS serializer golden matches independent Python encoding:', golden['frameSha256'])
    else:
        golden = json.loads((ROOT / GOLDEN).read_text())
        assert bytes.fromhex(golden['frameHex']) == spec_golden()
        print(run.stdout, end='')
    print('Source/test before/after pins unchanged:', before == after)


if __name__ == '__main__':
    main()
