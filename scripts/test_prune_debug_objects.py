import fcntl
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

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
        (self.debug / "incremental").mkdir()
        for name in (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"):
            with (self.debug / name).open("w") as file:
                fcntl.flock(file, fcntl.LOCK_EX)
                with self.assertRaises(BlockingIOError):
                    prune.prune(self.target, apply=True)
                with self.assertRaises(BlockingIOError):
                    prune.prune_incremental(self.target, apply=True)
                with self.assertRaises(BlockingIOError):
                    prune.trim_to_budget(self.target, 1, apply=True)
        self.assertTrue(self.old.exists())

    def cache(self, number, crate="launcher"):
        directory = self.debug / "incremental" / f"{crate}-{number:013}"
        session = directory / ("s-hpb2l20fpp-16a513h-" + "a" * 25)
        session.mkdir(parents=True)
        (session / "dep-graph.bin").touch()
        lock = directory / "s-hpb2l20fpp-16a513h.lock"
        lock.touch()
        for path in (directory, session, lock):
            os.utime(path, (number, number))
        return directory

    def test_incremental_keeps_four_per_crate_and_all_recent_caches(self):
        caches = [self.cache(i) for i in range(6)]
        other = self.cache(1, "launcher_core")
        os.utime(caches[1], None)
        for path in caches[2:]:
            os.utime(path, None)
        self.assertEqual(prune.prune_incremental(self.target), 1)
        self.assertTrue(caches[0].exists())
        self.assertEqual(prune.prune_incremental(self.target, apply=True), 1)
        self.assertFalse(caches[0].exists())
        self.assertTrue(all(p.exists() for p in [other, self.old, *caches[1:]]))
        self.assertEqual(prune.prune_incremental(self.target, apply=True), 0)

    def test_incremental_skips_redirects_unknown_and_unfinished_sessions(self):
        caches = [self.cache(i) for i in range(9)]
        redirected = self.cache(0, "other")
        (redirected.parent / "launcher-aaaaaaaaaaaaa").symlink_to(redirected)
        (caches[0] / "s-some-crate-working").mkdir()
        os.utime(caches[0], (0, 0))
        next(caches[1].glob("*/dep-graph.bin")).unlink()
        for path in caches[1].iterdir():
            os.utime(path, (1, 1))
        self.assertEqual(prune.prune_incremental(self.target, apply=True), 3)
        self.assertTrue(all(p.exists() for p in [redirected, *caches[:2], *caches[5:]]))
        directory = self.debug / "incremental"
        directory.rename(self.target / "elsewhere")
        directory.symlink_to(self.target / "elsewhere")
        with self.assertRaises(RuntimeError):
            prune.prune_incremental(self.target, apply=True)

    def test_replaced_candidate(self):
        original = self.old.stat()
        self.current.replace(self.old)
        with self.assertRaises(RuntimeError):
            prune.remove(self.old, original)
        self.assertTrue(self.old.exists())

    def test_under_budget_does_not_scan_sessions_or_linked_images(self):
        self.cache(0)
        size = prune.cache_size(self.target)
        with patch.object(prune, "select_sessions", side_effect=AssertionError), \
                patch.object(prune, "obsolete_objects", side_effect=AssertionError):
            self.assertEqual(prune.trim_to_budget(self.target, size, True), (size, size, 0, 0))
        self.assertTrue(self.old.exists())

    def test_budget_reclaims_oldest_until_low_water_mark_and_then_stops(self):
        caches = [self.cache(i) for i in range(7)]
        for directory in caches[:3]:
            next(directory.glob("*/dep-graph.bin")).write_bytes(os.urandom(256 * 1024))
        size = prune.cache_size(self.target)
        limit = size - 1
        with patch.object(prune, "obsolete_objects", side_effect=AssertionError):
            preview = prune.trim_to_budget(self.target, limit)
            self.assertEqual(preview[2:], (1, 0))
            self.assertTrue(caches[0].exists())
            result = prune.trim_to_budget(self.target, limit, True)
            self.assertEqual(result[2:], (1, 0))
            self.assertLessEqual(result[1], limit * 4 // 5)
            self.assertEqual(prune.trim_to_budget(self.target, limit, True)[2:], (0, 0))
        self.assertFalse(caches[0].exists())
        self.assertTrue(all(p.exists() for p in caches[1:] + [self.old]))

    def test_budget_does_not_double_count_hard_links_or_remove_unknown_files(self):
        caches = [self.cache(i) for i in range(7)]
        session = next(caches[0].glob("*/dep-graph.bin")).parent
        data = session / "dep-graph.bin"
        data.write_bytes(os.urandom(65536))
        allocated = data.stat().st_blocks * 512
        os.link(data, session / "metadata.rmeta")
        os.link(data, self.deps / "shared.rmeta")
        extra = next(caches[1].glob("*/dep-graph.bin")).parent / "notes.txt"
        extra.touch()
        for path in (session, extra.parent):
            os.utime(path, (1, 1))
        directory = self.debug / "incremental"
        self.assertEqual(prune.select_sessions(directory)[1], 0)
        (self.deps / "shared.rmeta").unlink()
        self.assertEqual(prune.select_sessions(directory)[1], allocated)
        prune.trim_to_budget(self.target, 1, True)
        self.assertTrue(extra.exists())
        self.assertTrue(all(p.exists() for p in caches[-4:]))

    def test_budget_fallback_keeps_referenced_and_recent_debug_objects(self):
        protected = self.unit("inuse00")
        (self.debug / "test image").write_bytes(macho(2) + os.fsencode(protected))
        recent = self.unit("recent0")
        os.utime(recent, None)
        os.utime(self.archive, None)
        result = prune.trim_to_budget(self.target, 1, True)
        self.assertEqual(result[2:], (0, 1))
        self.assertGreater(result[1], 1)
        self.assertFalse(self.old.exists())
        self.assertTrue(all(p.exists() for p in [self.current, self.archive, protected, recent]))

    def test_budget_abandons_plan_if_compilation_finished_during_scan(self):
        def scan(*_):
            (self.deps / "new-build").touch()
            return [(self.old, self.old.stat())]

        with patch.object(prune, "obsolete_objects", side_effect=scan):
            with self.assertRaises(BlockingIOError):
                prune.trim_to_budget(self.target, 1, True)
        self.assertTrue(self.old.exists())

    def test_budget_setting_and_disable(self):
        with patch.dict(os.environ, {prune.LIMIT_ENV: "0"}), \
                patch.object(prune, "cache_size", side_effect=AssertionError):
            prune.run_budget(self.target, True)
        with patch.dict(os.environ, {prune.LIMIT_ENV: "12"}), \
                patch.object(prune, "trim_to_budget", return_value=(0, 0, 0, 0)) as trim:
            prune.run_budget(self.target, True)
            trim.assert_called_once_with(self.target, 12 * prune.GIB, True)
        with patch.dict(os.environ, {prune.LIMIT_ENV: "-1"}):
            with self.assertRaises(ValueError):
                prune.run_budget(self.target, True)


if __name__ == "__main__":
    unittest.main()
