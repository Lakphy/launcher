"""Preview obsolete macOS Debug objects. Only use --apply if no old copies
outside this debug directory still need their original debug symbols.
"""

import argparse
import fcntl
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

# Restrict cleanup to the workspace's libraries and rustc's incremental naming
# scheme. A binary or test can need its standalone .o files for breakpoints.
OBJECT = re.compile(
    rb"(launcher(?:_(?:client|core|diagnostics|manager|protocol|transport))?"
    rb"-[0-9a-f]{16})\.([0-9a-z]{25})\.([0-9a-z]{7})\.rcgu\.o"
)
MACHO = {bytes.fromhex(h) for h in (
    "feedface", "feedfacf", "cafebabe", "cafebabf",
    "cefaedfe", "cffaedfe", "bebafeca", "bfbafeca",
)}


def linked_objects(debug):
    """Keep every reference, including N_OSO paths and archive member names."""
    def fail(error):
        raise error

    keep = set()
    for folder, _, files in os.walk(debug, onerror=fail):
        for name in files:
            path = os.path.join(folder, name)
            info = os.lstat(path)
            if not stat.S_ISREG(info.st_mode) or info.st_size < 32:
                continue
            with open(path, "rb", buffering=0) as source:
                header = source.read(16)
                if header[:4] not in MACHO or is_object(header):
                    continue
                # Look directly in linked Mach-O string tables. False positives
                # only retain extra objects. No reliance on dsymutil formatting.
                tail = header
                while chunk := source.read(1 << 20):
                    data = tail + chunk
                    keep.update(match[0] for match in OBJECT.finditer(data))
                    tail = data[-128:]  # A member name may span adjacent reads.
    return keep


def is_object(header):
    # 64-bit little-endian Mach-O, MH_OBJECT.
    return header[:4] == b"\xcf\xfa\xed\xfe" and header[12:16] == b"\x01\0\0\0"


def candidates(debug):
    deps = debug / "deps"
    by_library = {}
    for path in deps.iterdir():
        match = OBJECT.fullmatch(os.fsencode(path.name))
        if match:
            by_library.setdefault(match[1], []).append((path, match))

    for key, objects in by_library.items():
        stem = key.decode()
        archive = deps / f"lib{stem}.rlib"
        fingerprint = debug / ".fingerprint" / stem.replace("_", "-")
        if (deps / stem).exists() or not archive.is_file() or archive.is_symlink():
            continue
        if not (fingerprint / f"lib-{stem.split('-')[0]}.json").is_file():
            continue

        # Accept only older generations of units proven to be in this library.
        built = archive.stat().st_mtime_ns
        members = subprocess.check_output(["/usr/bin/ar", "-t", archive]).splitlines()
        current = [OBJECT.fullmatch(m) for m in members if m.endswith(b".rcgu.o")]
        if not current or any(not m or m[1] != key for m in current):
            continue
        generations = {m[3] for m in current}
        if len(generations) != 1:
            continue
        units = {m[2] for m in current}
        for path, match in objects:
            if match[2] not in units or match[3] in generations:
                continue
            info = path.lstat()
            if (stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                    and info.st_size >= 32 and info.st_mtime_ns < built):
                with path.open("rb", buffering=0) as source:
                    if is_object(source.read(16)):
                        yield path, info


def remove(path, previous):
    now = path.lstat()
    if (not os.path.samestat(previous, now) or now.st_nlink != 1
            or now.st_ctime_ns != previous.st_ctime_ns or now.st_size != previous.st_size):
        raise RuntimeError(f"Object changed during scan: {path}")
    path.unlink()


def prune(target, apply=False):
    debug = target / "debug"
    lock = debug / ".cargo-lock"
    if debug.is_symlink() or (debug / "deps").is_symlink() or lock.is_symlink():
        raise RuntimeError("Refusing a redirected Cargo directory or lock")
    with lock.open("r+b" if apply else "rb") as file:
        if apply:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        objects = list(candidates(debug))
        protected = linked_objects(debug) if objects else set()
        stale = [(p, s) for p, s in objects if os.fsencode(p.name) not in protected]
        if apply:
            if not os.path.samestat(os.fstat(file.fileno()), lock.lstat()):
                raise RuntimeError("Cargo lock changed during scan")
            for path, info in stale:
                remove(path, info)
        return len(stale), sum(s.st_blocks * 512 for _, s in stale)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    root = Path(__file__).resolve().parents[1]
    parser.add_argument(
        "--target-dir", type=Path,
        default=root / (os.environ.get("CARGO_TARGET_DIR") or "target"),
    )
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("Only macOS Debug builds are supported")
    try:
        count, size = prune(args.target_dir.resolve(), args.apply)
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Stopped: {error}\n")
    action = "Removed" if args.apply else "Would remove"
    print(f"{action} {count} old library objects ({size / 2**20:.2f} MiB) under {args.target_dir}")
