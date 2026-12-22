"""Preview obsolete macOS Debug objects, incremental caches, or a budget pass.
Only objects referenced inside the debug directory can be protected.
"""

import argparse
from contextlib import contextmanager, ExitStack
import fcntl
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

GIB = 1024 ** 3
DAY = 24 * 60 * 60
LIMIT_ENV = "LAUNCHER_BUILD_CACHE_LIMIT_GIB"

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


def candidates(debug, cutoff=None):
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
            if cutoff is not None and info.st_mtime >= cutoff:
                continue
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


@contextmanager
def cargo_locks(debug, apply):
    # Newer Cargo versions can lock the build and artifact directories separately.
    with ExitStack() as stack:
        locks = []
        for name in (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"):
            path = debug / name
            if path.is_symlink():
                raise RuntimeError("Refusing a redirected Cargo lock")
            if name != ".cargo-lock" and not path.exists():
                continue
            file = stack.enter_context(path.open("r+b" if apply else "rb"))
            if apply:
                fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
            locks.append((file, path))

        def verify():
            for file, path in locks:
                if not os.path.samestat(os.fstat(file.fileno()), path.lstat()):
                    raise RuntimeError("Cargo lock changed during scan")

        yield verify


def obsolete_objects(debug, cutoff=None):
    objects = list(candidates(debug, cutoff))
    protected = linked_objects(debug) if objects else set()
    return [(p, s) for p, s in objects if os.fsencode(p.name) not in protected]


def prune(target, apply=False):
    debug = target / "debug"
    if debug.is_symlink() or (debug / "deps").is_symlink():
        raise RuntimeError("Refusing a redirected Cargo directory")
    with cargo_locks(debug, apply) as verify:
        stale = obsolete_objects(debug)
        if apply:
            verify()
            for path, info in stale:
                remove(path, info)
        return len(stale), sum(s.st_blocks * 512 for _, s in stale)


# Keep room for desktop, daemon, check and test variants of the same crate.
# These are disposable rustc sessions, never the .o paths used by LLDB in deps.
INCREMENTAL = re.compile(
    r"(launcher(?:_(?:client|core|diagnostics|manager|protocol|transport|debug_daemon|js_repl))?)"
    r"-[a-z0-9]{13}"
)


def completed_sessions(path, cutoff):
    # Unfinished sessions and unrecognized layouts must not be moved.
    completed = False
    for entry in path.iterdir():
        if entry.is_symlink() or entry.stat().st_mtime >= cutoff:
            return False
        if entry.is_file() and re.fullmatch(r"s-[a-z0-9]+-[a-z0-9]+\.lock", entry.name):
            continue
        if not re.fullmatch(r"s-[a-z0-9]+-[a-z0-9]+-[a-z0-9]{25}", entry.name):
            return False
        if not (entry / "dep-graph.bin").is_file():
            return False
        completed = True
    return completed


def old_sessions(directory):
    groups = {}
    cutoff = time.time() - DAY
    for path in directory.iterdir():
        match = INCREMENTAL.fullmatch(path.name)
        if match and not path.is_symlink() and path.is_dir():
            groups.setdefault(match[1], []).append((path.stat().st_mtime, path))

    for group in groups.values():
        for modified, path in sorted(group, reverse=True)[4:]:
            if modified < cutoff and completed_sessions(path, cutoff):
                yield path


def session_files(path):
    """Skip unrecognized files. A session may share objects with deps or another session."""
    files = []
    for entry in path.iterdir():
        if entry.is_dir() and not entry.is_symlink():
            with os.scandir(entry) as members:
                for member in members:
                    if not member.is_file(follow_symlinks=False) or not re.fullmatch(
                        r"(?:dep-graph|query-cache|thin-lto-past-keys|work-products)\.bin"
                        r"|metadata\.rmeta|[a-z0-9]{25}\.(?:o|pre-lto\.bc)", member.name
                    ):
                        return
                    files.append(member.stat(follow_symlinks=False))
    return files


def select_sessions(directory, needed=None):
    if not directory.is_dir():
        return [], 0
    remaining_links = {}
    chosen = []
    freed = 0
    for path in sorted(old_sessions(directory), key=lambda p: p.stat().st_mtime_ns):
        files = session_files(path)
        if not files:
            continue
        for info in files:
            if info.st_nlink > 1:
                key = info.st_dev, info.st_ino
                remaining_links[key] = remaining_links.get(key, info.st_nlink) - 1
                if remaining_links[key]:
                    continue
            freed += info.st_blocks * 512
        chosen.append((path, path.stat()))
        if needed is not None and freed >= needed:
            break
    return chosen, freed


def generation(debug):
    # Cargo may finish an entire build during an unlocked scan.
    stamps = []
    for path in (debug, debug / "deps", debug / "incremental", debug / ".fingerprint"):
        if path.is_symlink():
            raise RuntimeError(f"Refusing a redirected Cargo directory: {path}")
        if path.exists():
            info = path.stat()
            stamps.append((info.st_ino, info.st_mtime_ns))
    return stamps


def check_generation(debug, before):
    if generation(debug) != before:
        raise BlockingIOError("Build changed during cache scan")


def discard(debug, before, sessions, objects):
    # Scans and recursive deletion never hold Cargo locks. Between small
    # batches of unlinks a new build can take priority and invalidate our plan.
    for start in range(0, len(objects), 64):
        with cargo_locks(debug, True) as verify:
            check_generation(debug, before)
            verify()
            for path, info in objects[start:start + 64]:
                remove(path, info)
            before = generation(debug)

    if sessions:
        with ExitStack() as cleanup:
            with cargo_locks(debug, True) as verify:
                check_generation(debug, before)
                verify()
                trash = cleanup.enter_context(TemporaryDirectory(dir=debug, prefix=".retired-"))
                for path, info in sessions:
                    now = path.lstat()
                    if (not os.path.samestat(now, info) or now.st_ctime_ns != info.st_ctime_ns
                            or not completed_sessions(path, time.time() - DAY)):
                        raise BlockingIOError("Incremental session changed during cache scan")
                    path.rename(Path(trash) / path.name)


def prune_incremental(target, apply=False):
    debug = target / "debug"
    if target.is_symlink() or debug.is_symlink():
        raise RuntimeError("Refusing a redirected incremental cache")
    if not (debug / "incremental").is_dir():
        return 0
    with cargo_locks(debug, apply):
        before = generation(debug)
    sessions, _ = select_sessions(debug / "incremental")
    if apply:
        discard(debug, before, sessions, [])
    return len(sessions)


def cache_size(target):
    # A single du invocation counts hard links between incremental and deps once.
    # Leave releases, installation backups, SDK source and toolchains out of quota.
    paths = [target / "debug"]
    cache = target.parent / ".launcher-cache"
    if target.name == "target" and not cache.is_symlink():
        paths.append(cache / "web-ui")
        if not (cache / "computer-use").is_symlink():
            paths.append(cache / "computer-use/debug")
        host = cache / "cua-host"
        if not host.is_symlink() and host.is_dir():
            paths.extend(p for p in host.iterdir()
                         if p.name == "target" or re.fullmatch("[0-9a-f]{64}", p.name))
    roots = [p for p in paths if not p.is_symlink() and p.is_dir()]
    if not roots:
        return 0
    output = subprocess.check_output(["/usr/bin/du", "-sk", *roots])
    return sum(int(line.split()[0]) for line in output.splitlines()) * 1024


def trim_to_budget(target, limit, apply=False):
    debug = target / "debug"
    if target.is_symlink() or debug.is_symlink():
        raise RuntimeError("Refusing a redirected build cache")
    if not debug.is_dir():
        return 0, 0, 0, 0
    # Don't even start a scan alongside a running build. Reacquire for mutations.
    with cargo_locks(debug, apply):
        before = generation(debug)
    size = cache_size(target)
    if size <= limit:
        return size, size, 0, 0

    goal = limit * 4 // 5
    sessions, freed = select_sessions(debug / "incremental", size - goal)
    remaining = size - freed
    objects = []
    if remaining > goal and (debug / "deps").is_dir():
        # Archive and Mach-O inspection is only needed under sustained pressure.
        stale = obsolete_objects(debug, time.time() - DAY)
        for path, info in sorted(stale, key=lambda pair: pair[1].st_mtime_ns):
            objects.append((path, info))
            remaining -= info.st_blocks * 512
            if remaining <= goal:
                break
    if apply and (objects or sessions):
        discard(debug, before, sessions, objects)
        remaining = cache_size(target)
    return size, remaining, len(sessions), len(objects)


def run_budget(target, apply):
    gib = int(os.environ.get(LIMIT_ENV, "20"))
    if gib < 0:
        raise ValueError(f"{LIMIT_ENV} must be a nonnegative integer")
    if not gib:
        return
    limit = gib * GIB
    size, remaining, sessions, objects = trim_to_budget(target, limit, apply)
    if not apply or size > limit:
        action = "Removed" if apply else "Would remove"
        print(f"[launcher-dev] Cache {size / GIB:.2f} GiB, limit {gib} GiB. "
              f"{action} {sessions} incremental directories and {objects} old objects. "
              f"Remaining {remaining / GIB:.2f} GiB.")
    if remaining > limit:
        print("[launcher-dev] Still above budget. Keeping recent and protected files.",
              file=sys.stderr)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    root = Path(__file__).resolve().parents[1]
    parser.add_argument(
        "--target-dir", type=Path,
        default=root / (os.environ.get("CARGO_TARGET_DIR") or "target"),
    )
    parser.add_argument("--apply", action="store_true")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--incremental", action="store_true",
                      help="Only trim old Launcher incremental caches, never debug objects")
    mode.add_argument("--budget", action="store_true",
                      help=f"Trim above {LIMIT_ENV} (default 20 GiB, 0 disables)")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("Only macOS Debug builds are supported")
    action = "Removed" if args.apply else "Would remove"
    try:
        if args.budget:
            run_budget(args.target_dir, args.apply)
            sys.exit(0)
        if args.incremental:
            count = prune_incremental(args.target_dir, args.apply)
            print(f"{action} {count} old incremental caches under {args.target_dir}")
            sys.exit(0)
        count, size = prune(args.target_dir.resolve(), args.apply)
    except (BlockingIOError, FileNotFoundError) as error:
        parser.exit(75 if args.budget else 1, f"Skipped: {error}\n")
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Stopped: {error}\n")
    print(f"{action} {count} old library objects ({size / 2**20:.2f} MiB) under {args.target_dir}")
