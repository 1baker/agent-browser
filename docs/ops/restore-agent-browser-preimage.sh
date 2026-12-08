#!/usr/bin/env bash
# Draft operator tool for a quiesced workstation or disposable fixture.
# Usage:
#   restore-agent-browser-preimage.sh backup ROOT NEW_BUNDLE
#   restore-agent-browser-preimage.sh restore ROOT BUNDLE [--dry-run]
# Run as the workstation owner. Use absolute, canonical paths and keep the
# private bundle outside ROOT. The bundle belongs to this exact root inode.
# The bundle contains secrets. Keep its directory private (0700), never attach
# or upload the bundle, and delete it after cutover acceptance.
# Keep the workstation quiesced from the start of backup or restore through
# verification. The tool performs filesystem recovery only.
set -euo pipefail
umask 077

exec python3 - "$@" <<'PY'
import argparse
import fnmatch
import hashlib
import json
import os
from pathlib import Path
import stat
import tarfile
import tempfile


# Workstation install paths and metadata observed in #1846 S0c. Keep
# Guacamole databases/backups, runtime profiles and browser caches out.
TREES = (
    ".agent-browser/service",
    ".agent-browser/runtime-adoption",
    ".agent-browser/convergence",
    ".agent-browser/install-staging",
    ".local/lib/agent-browser",
)
FILES = (
    ".agent-browser/config.json",
    ".agent-browser/dashboard-ingress.json",
    ".agent-browser/.env",
    ".agent-browser/guacamole/.env",
    ".agent-browser/guacamole/secrets/guacamole.env",
    ".local/bin/agent-browser",
)
DIRECTORIES = (
    ".agent-browser/guacamole/state",
    ".agent-browser/guacamole/backups",
)
UNIT_DIR = ".config/systemd/user"


def fail(message):
    raise ValueError(message)


def node(path):
    try:
        return path.lstat()
    except FileNotFoundError:
        return None


def absolute_path(value):
    path = Path(value)
    if not path.is_absolute() or str(path) != value or path.resolve() != path or path == Path("/"):
        fail(f"expected an absolute canonical path: {value}")
    return path


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def allowed_unit(name):
    return name.startswith("agent-browser-") or fnmatch.fnmatchcase(name, "*guacamole*")


def inventory(root, link_root=None):
    """Collect managed entries plus their structural ancestors, without following links."""
    entries = {}
    link_root = link_root or root
    device = root.lstat().st_dev

    def visit(relative, directory=False, recursive=False):
        path = root / relative
        info = node(path)
        if info is None:
            return False
        if info.st_uid != os.geteuid():
            fail(f"unexpected owner: {path}")
        if info.st_dev != device:
            fail(f"unexpected filesystem: {path}")
        if directory and not stat.S_ISDIR(info.st_mode):
            fail(f"expected a real directory: {path}")
        mode = stat.S_IMODE(info.st_mode)
        if mode & 0o7000:
            fail(f"unexpected special mode bits: {path}")
        identity = {"mode": mode, "gid": info.st_gid}
        if stat.S_ISDIR(info.st_mode):
            identity["type"] = "directory"
        elif stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
            identity.update(type="file", sha256=sha256(path))
        elif stat.S_ISLNK(info.st_mode):
            target = os.readlink(path)
            lexical = Path(os.path.normpath(link_root / relative.parent / target))
            if not lexical.is_relative_to(link_root):
                fail(f"link target outside workstation root: {path}")
            identity.update(type="link", target=target)
        else:
            fail(f"unexpected file type or hard link: {path}")
        entries[str(relative)] = identity
        if recursive and identity["type"] == "directory":
            for child in path.iterdir():
                visit(relative / child.name, recursive=True)
        return True

    def add(name, directory=False, recursive=False):
        relative = Path(name)
        for parent in reversed(relative.parents[:-1]):
            if not visit(parent, directory=True):
                return False
        return visit(relative, directory=directory, recursive=recursive)

    for name in TREES:
        add(name, directory=True, recursive=True)
    for name in FILES:
        add(name)
        if entries.get(name, {}).get("type") == "directory":
            fail(f"expected file or symlink: {root / name}")
    for name in DIRECTORIES:
        add(name, directory=True)
    if add(UNIT_DIR, directory=True):
        for child in (root / UNIT_DIR).iterdir():
            relative = child.relative_to(root)
            if child.name.endswith((".wants", ".requires")):
                # Do not inspect unrelated systemd entries via symlinks.
                if child.is_symlink() or not child.is_dir():
                    continue
                add(relative, directory=True)
                for link in child.iterdir():
                    if allowed_unit(link.name):
                        add(link.relative_to(root))
                        if entries[str(link.relative_to(root))]["type"] != "link":
                            fail(f"expected unit activation symlink: {link}")
            elif allowed_unit(child.name):
                drop_in = child.name.endswith(".d")
                add(relative, directory=drop_in, recursive=drop_in)
                if not child.name.endswith(".d") and entries[str(relative)]["type"] == "directory":
                    fail(f"expected unit file or symlink: {child}")
    return entries


def check_bundle_file(path):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
            or info.st_mode & 0o077 or info.st_nlink != 1):
        fail(f"expected a private, owner-held bundle file: {path}")


def restore(root, bundle, identity, dry_run):
    if bundle.lstat().st_uid != os.geteuid() or bundle.lstat().st_mode & 0o077:
        fail(f"expected a private, owner-held bundle directory: {bundle}")
    archive = bundle / "preimage.tar"
    manifest = bundle / "manifest.json"
    for path in (archive, manifest):
        check_bundle_file(path)
    saved = json.loads(manifest.read_text())
    if saved["root"] != identity:
        fail("bundle is bound to a different root path, inode or owner")
    if saved["archiveSha256"] != sha256(archive):
        fail("preimage archive does not match its SHA-256 manifest")
    current = inventory(root)
    expected = saved["entries"]

    # Validate archive shape before extracting or touching the workstation.
    with tarfile.open(archive, "r:") as tar:
        members = tar.getmembers()
        if len(members) != len(expected) or {member.name for member in members} != set(expected):
            fail("archive membership does not match the manifest")
        for member in members:
            path = Path(member.name)
            if path.is_absolute() or ".." in path.parts or str(path) != member.name or path == Path("."):
                fail(f"unexpected archive path: {member.name}")
            entry = expected[member.name]
            if member.name not in current and node(root / path) is not None:
                fail(f"unexpected existing target path: {root / path}")
            for parent in path.parents[:-1]:
                if expected.get(str(parent), {}).get("type") != "directory":
                    fail(f"archive parent is not a real directory: {parent}")
            if member.uid != os.geteuid() or member.gid != entry["gid"] or member.mode != entry["mode"]:
                fail(f"unexpected archive ownership or mode: {path}")
            if member.isdir() and entry["type"] == "directory":
                continue
            if member.isreg() and entry["type"] == "file":
                with tar.extractfile(member) as stream:
                    if hashlib.file_digest(stream, "sha256").hexdigest() == entry["sha256"]:
                        continue
            if member.issym() and entry["type"] == "link" and member.linkname == entry["target"]:
                if Path(os.path.normpath(root / path.parent / member.linkname)).is_relative_to(root):
                    continue
            fail(f"unexpected archive entry: {path}")

    # Changes are computed from both inventories, including paths missing in
    # the preimage. A directory with unmanaged children must never be removed.
    changes = {name for name in current.keys() | expected.keys()
               if current.get(name) != expected.get(name)}
    groups = set(os.getgroups()) | {os.getegid()}
    for name in changes:
        old = current.get(name)
        new = expected.get(name)
        if new and new["gid"] not in groups:
            fail(f"caller cannot restore group for {name}")
        if old and old["type"] == "directory" and (not new or new["type"] != "directory"):
            for child in (root / name).iterdir():
                if str(child.relative_to(root)) not in changes:
                    fail(f"directory contains an unmanaged path: {child}")

    for name in sorted(changes):
        print(f"{'restore' if name in expected else 'remove'} {name}")
    if dry_run or not changes:
        return

    # Committed generation directories are 0555. Only owned directories
    # whose contents change need temporary owner write permission.
    parents = {str(Path(name).parent) for name in changes} - {"."}
    with tempfile.TemporaryDirectory(prefix=".agent-browser-restore-", dir=root) as staging:
        staging = Path(staging)
        with tarfile.open(archive, "r:") as tar:
            # Every member and its parents were checked above. Materialize links
            # only as leaves and never traverse them during restore.
            tar.extractall(staging, filter="fully_trusted")
        # Preserve group ownership and validate managed scope before changing
        # any workstation path. Absolute links still refer to the original root.
        for name, entry in expected.items():
            os.chown(staging / name, -1, entry["gid"], follow_symlinks=False)
        if inventory(staging, link_root=root) != expected:
            fail("staged preimage does not match the managed inventory")
        for name in parents:
            for base, entries in ((staging, expected), (root, current)):
                entry = entries.get(name)
                if entry and entry["type"] == "directory" and not entry["mode"] & stat.S_IWUSR:
                    (base / name).chmod(entry["mode"] | stat.S_IWUSR)

        for name in sorted(changes, key=lambda entry: (-len(Path(entry).parts), entry)):
            old = current.get(name)
            new = expected.get(name)
            if old is None or (new and old["type"] == new["type"]):
                continue
            path = root / name
            if old["type"] == "directory":
                path.rmdir()
            else:
                path.unlink()

        for name in sorted(changes, key=lambda entry: (len(Path(entry).parts), entry)):
            new = expected.get(name)
            if new is None:
                continue
            path = root / name
            if new["type"] == "directory":
                path.mkdir(exist_ok=True)
            else:
                os.replace(staging / name, path)
                os.chown(path, -1, new["gid"], follow_symlinks=False)

        for name in sorted(changes | parents, key=lambda entry: (-len(Path(entry).parts), entry)):
            new = expected.get(name)
            if new and new["type"] == "directory":
                path = root / name
                if path.lstat().st_gid != new["gid"]:
                    os.chown(path, -1, new["gid"])
                path.chmod(new["mode"])

    if inventory(root) != expected:
        fail("restored inventory does not match the preimage")


def main():
    parser = argparse.ArgumentParser(description="Back up or restore Agent Browser workstation files")
    parser.add_argument("action", choices=("backup", "restore"))
    parser.add_argument("root")
    parser.add_argument("bundle")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    root = absolute_path(args.root)
    bundle = absolute_path(args.bundle)
    if not root.is_dir() or root.lstat().st_uid != os.geteuid() or os.geteuid() == 0:
        fail("the workstation root must be a real directory owned by the non-root caller")
    if bundle.is_relative_to(root) or root.is_relative_to(bundle):
        fail("bundle and workstation root must be separate")
    root_info = root.lstat()
    identity = {"path": str(root), "dev": root_info.st_dev,
                "inode": root_info.st_ino, "uid": root_info.st_uid}
    if args.action == "restore":
        restore(root, bundle, identity, args.dry_run)
        return
    if args.dry_run:
        fail("--dry-run applies to restore only")
    entries = inventory(root)
    bundle.mkdir(mode=0o700)
    archive = bundle / "preimage.tar"
    with tarfile.open(archive, "x:") as tar:
        for name in sorted(entries):
            tar.add(root / name, arcname=name, recursive=False)
    if inventory(root) != entries:
        fail("workstation changed during backup")
    manifest = {"root": identity, "entries": entries, "archiveSha256": sha256(archive)}
    (bundle / "manifest.json").write_text(json.dumps(manifest, sort_keys=True) + "\n")


try:
    main()
except (OSError, ValueError, KeyError, tarfile.TarError) as error:
    raise SystemExit(f"restore-agent-browser-preimage: {error}")
PY
