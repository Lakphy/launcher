import fcntl
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest

import prune_debug_objects as prune

KEY = "launcher_core-0123456789abcdef"
UNIT = "x" * 25


def macho(kind):
    # Synthetic arm64 Mach-O header. No compiler or running process needed.
    return bytes.fromhex("cffaedfe0c00000100000000") + kind.to_bytes(4, "little") + bytes(16)


class PruneTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.target = Path(tmp.name)
        self.debug = self.target / "debug"
        self.deps = self.debug / "deps"
        self.deps.mkdir(parents=True)
        self.lock = self.debug / ".cargo-lock"
        self.lock.touch()
        self.fingerprint = self.debug / ".fingerprint" / KEY.replace("_", "-")
        self.fingerprint.mkdir(parents=True)
        (self.fingerprint / "lib-launcher_core.json").touch()
        self.old = self.unit("old0000")
        self.current = self.unit("new0000")
        self.archive = self.deps / f"lib{KEY}.rlib"
        self.pack(self.current)

    def unit(self, gen, key=KEY, unit=UNIT):
        path = self.deps / f"{key}.{unit}.{gen}.rcgu.o"
        path.write_bytes(macho(1))
        os.utime(path, (1, 1))
        return path

    def pack(self, member):
        subprocess.run(["/usr/bin/ar", "-qcS", self.archive, member], check=True)

    def test_preview_and_apply(self):
        self.assertEqual(prune.prune(self.target)[0], 1)
        self.assertTrue(self.old.exists())
        self.assertEqual(prune.prune(self.target, apply=True)[0], 1)
        self.assertFalse(self.old.exists())
        self.assertTrue(self.current.exists())
        self.assertEqual(prune.prune(self.target, apply=True), (0, 0))

    def test_never_remove_uncertain_objects(self):
        os.link(self.old, self.debug / "incremental-link")
        self.unit("unknown", key=KEY.replace("launcher_core", "launcher_plugin"))
        self.unit("unused1", unit="y" * 25)
        self.unit("invalid").write_bytes(b"not an object" * 4)
        self.unit("header0").write_bytes(macho(2))
        self.unit("short")
        future = self.unit("future0")
        t = self.archive.stat().st_mtime_ns + 1
        os.utime(future, ns=(t, t))
        (self.deps / f"{KEY}.{UNIT}.symlink.rcgu.o").symlink_to(self.current)
        self.assertEqual(prune.prune(self.target, apply=True), (0, 0))

    def test_linked_paths_and_archive_members_survive(self):
        member = self.unit("member0")
        # Both names survive even for a non-executable file and a split read.
        image = self.debug / "Helper With Spaces"
        image.write_bytes(macho(2) + bytes((1 << 20) - 66) + os.fsencode(self.old)
                          + b"\0other.rlib(" + os.fsencode(member.name) + b")\0")
        self.assertEqual(prune.prune(self.target, apply=True), (0, 0))

    def test_bin_or_mixed_generation_is_not_an_eligible_library(self):
        binary = self.deps / KEY
        binary.touch()
        self.assertEqual(prune.prune(self.target, apply=True), (0, 0))
        binary.unlink()
        self.pack(self.unit("second0"))
        self.assertEqual(prune.prune(self.target, apply=True), (0, 0))

    def test_locked_profile(self):
        with self.lock.open("rb") as file:
            fcntl.flock(file, fcntl.LOCK_EX)
            with self.assertRaises(BlockingIOError):
                prune.prune(self.target, apply=True)
        self.assertTrue(self.old.exists())

    def test_replaced_candidate(self):
        original = self.old.stat()
        self.current.replace(self.old)
        with self.assertRaises(RuntimeError):
            prune.remove(self.old, original)
        self.assertTrue(self.old.exists())


if __name__ == "__main__":
    unittest.main()
