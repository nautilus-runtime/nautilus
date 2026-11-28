#!/bin/bash
set -euo pipefail

exec python3 - "$0" "$@" <<'PY'
import ctypes
import errno
import gzip
import hashlib
import os
from pathlib import Path
import plistlib
import re
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile


PROBE = "bin/nautilus-pod-probe"
FILES = {PROBE: 0o755, "share/nautilus/kernel": 0o644, "share/nautilus/init-rootfs.tar.gz": 0o644}
QUARANTINE = b"com.apple.quarantine"


def run(*args):
    result = subprocess.run(args, capture_output=True, env={**os.environ, "LC_ALL": "C"})
    if result.returncode != 0:
        detail = result.stderr.decode(errors="replace").strip()
        raise ValueError(f"{Path(args[0]).name} failed: {detail}")
    return result


def regular_file(path):
    stream = os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb")
    info = os.fstat(stream.fileno())
    if not stat.S_ISREG(info.st_mode) or info.st_size == 0:
        stream.close()
        raise ValueError(f"Expected a nonempty regular file: {path}")
    return stream


def quarantine_data(libc, descriptor):
    get_attribute = libc.fgetxattr
    get_attribute.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int]
    get_attribute.restype = ctypes.c_ssize_t
    size = get_attribute(descriptor, QUARANTINE, None, 0, 0, 0)
    if size < 0:
        code = ctypes.get_errno()
        if code in (errno.ENOATTR, errno.ENOTSUP):
            return None
        raise OSError(code, os.strerror(code))
    buffer = ctypes.create_string_buffer(size)
    length = get_attribute(descriptor, QUARANTINE, buffer, size, 0, 0)
    if length != size:
        raise ValueError("The archive quarantine attribute changed while reading it")
    return buffer.raw


def unpack(archive, stage):
    # The producer writes USTAR without extension records. Copy only fixed regular members.
    found = set()
    with gzip.open(archive, "rb") as stream:
        for _ in FILES:
            header = stream.read(tarfile.BLOCKSIZE)
            item = tarfile.TarInfo.frombuf(header, "utf-8", "surrogateescape")
            if (header[257:263] != b"ustar\0" or item.name not in FILES or item.name in found
                    or item.type not in (tarfile.REGTYPE, tarfile.AREGTYPE) or item.size <= 0):
                raise ValueError(f"Unexpected archive member: {item.name!r}")
            found.add(item.name)
            path = stage / item.name
            path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            with path.open("xb") as output:
                remaining = item.size
                while remaining:
                    block = stream.read(min(remaining, 1024 * 1024))
                    if not block:
                        raise ValueError(f"Truncated archive member: {item.name}")
                    output.write(block)
                    remaining -= len(block)
            path.chmod(FILES[item.name])
            padding = (-item.size) % tarfile.BLOCKSIZE
            if stream.read(padding) != bytes(padding):
                raise ValueError(f"Invalid padding after archive member: {item.name}")
        trailer = stream.read(64 * 1024)
        if (len(trailer) < 2 * tarfile.BLOCKSIZE or len(trailer) % tarfile.BLOCKSIZE
                or trailer.strip(b"\0") or stream.read(1)):
            raise ValueError("Unexpected data after the three archive members")


def install(archive_argument, prefix_argument):
    if sys.platform != "darwin" or run("/usr/sbin/sysctl", "-n", "hw.optional.arm64").stdout.strip() != b"1":
        raise ValueError("The release requires Apple Silicon macOS")
    version = run("/usr/bin/sw_vers", "-productVersion").stdout
    if int(version.split(b".")[0]) < 26:
        raise ValueError("The release requires macOS 26.0 or later")
    if os.geteuid() == 0:
        raise ValueError("Run this installer as the target user")

    archive = Path(archive_argument).absolute()
    name = Path(prefix_argument).name
    if not archive.name.endswith(".tar.gz") or name in ("", ".", ".."):
        raise ValueError("Provide a .tar.gz archive and a new installation directory")
    destination = Path(prefix_argument).absolute().parent.resolve(strict=True)
    prefix = destination / name
    if os.path.lexists(prefix):
        raise ValueError(f"Install prefix already exists: {prefix}")
    parent = destination.stat()
    if not stat.S_ISDIR(parent.st_mode) or parent.st_uid != os.geteuid() or parent.st_mode & 0o022:
        raise ValueError("Use an existing parent directory you own with no group or other write access")

    with regular_file(str(archive) + ".sha256") as sidecar:
        checksum = re.fullmatch(rb"([0-9a-fA-F]{64})  " + re.escape(os.fsencode(archive.name)) + rb"\n",
                                sidecar.read(1024))
    if not checksum:
        raise ValueError("Expected one SHA-256 checksum for the supplied archive filename")

    libc = ctypes.CDLL(None, use_errno=True)
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix=".nautilus-install.", dir=destination) as directory:
        work = Path(directory)
        staged_archive = work / "release.tar.gz"
        digest = hashlib.sha256()
        with regular_file(archive) as source, staged_archive.open("xb") as copy:
            quarantine = quarantine_data(libc, source.fileno())
            for block in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(block)
                copy.write(block)
        if digest.hexdigest().encode() != checksum[1].lower():
            raise ValueError("Archive SHA-256 mismatch")

        stage = work / "payload"
        unpack(staged_archive, stage)
        probe = stage / PROBE
        with probe.open("rb") as executable:
            head = executable.read(16)
        if len(head) != 16:
            raise ValueError("Expected an arm64 Mach-O executable")
        magic, cpu, _, kind = struct.unpack("<IIII", head)
        if (magic, cpu, kind) != (0xFEEDFACF, 0x0100000C, 2):
            raise ValueError("Expected an arm64 Mach-O executable")
        run("/usr/bin/codesign", "--verify", "--strict", str(probe))
        metadata = run("/usr/bin/codesign", "--display", "--verbose=4", str(probe))
        if b"Signature=adhoc" not in metadata.stderr.splitlines():
            raise ValueError("Expected an ad hoc signature")
        entitlement = run("/usr/bin/codesign", "--display", "--entitlements", "-", "--xml", str(probe))
        properties = plistlib.loads(entitlement.stdout) if entitlement.stdout else {}
        if not isinstance(properties, dict) or properties.get("com.apple.security.virtualization") is not True:
            raise ValueError("The executable is missing the virtualization entitlement")

        if quarantine is not None:
            for file in FILES:
                run("/usr/bin/xattr", "-wx", QUARANTINE.decode(), quarantine.hex(), str(stage / file))

        staged_archive.unlink()
        # RENAME_EXCL prevents replacing or writing into a prefix created concurrently.
        rename = libc.renamex_np
        rename.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
        rename.restype = ctypes.c_int
        if rename(os.fsencode(stage), os.fsencode(prefix), 0x00000004):
            code = ctypes.get_errno()
            raise OSError(code, f"Could not publish the install prefix: {os.strerror(code)}")
    print(f"Installed {prefix}")


if len(sys.argv) != 4:
    sys.exit(f"Usage: {sys.argv[1]} ARCHIVE.tar.gz NEW_INSTALL_PREFIX")
try:
    install(*sys.argv[2:])
except (OSError, ValueError, tarfile.TarError, EOFError, plistlib.InvalidFileException) as error:
    sys.exit(str(error))
PY
