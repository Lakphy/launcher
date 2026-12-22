from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import diagnostics


class DiagnosticsTests(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        for role in ("desktop", "daemon"):
            (self.root / role).mkdir()

    def write(self, role, **event):
        with (self.root / role / "events-1.jsonl").open("a", encoding="utf8") as stream:
            print(json.dumps(dict(event, process=role)), file=stream)

    def query(self, *args):
        out, err = StringIO(), StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            diagnostics.main(["--logs", str(self.root), *args])
        return out.getvalue(), err.getvalue()

    def test_merges_roles_limits_results_and_hides_sensitive_fields(self):
        request = "aaaabbbb-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
        self.write("desktop", name="rpc.client_started", timestamp_ms=9, request=request)
        self.write("desktop", name="rpc.client_failed", timestamp_ms=20, request=request,
                   error_excerpt="private text", unknown="private metadata")
        self.write("daemon", name="rpc.failed", timestamp_ms=10, request=request)
        self.write("daemon", name="rpc.other", timestamp_ms=30)
        out, err = self.query("--id", "AAAABBBB", "--limit", "2")
        self.assertFalse(err)
        self.assertNotIn("private", out)
        self.assertNotIn("rpc.other", out)
        self.assertNotIn("rpc.client_started", out)
        self.assertLess(out.index("rpc.failed"), out.index("rpc.client_failed"))

    def test_reads_legacy_failures_and_skips_truncated_records(self):
        self.write("daemon", name="rpc.failed", timestamp_ms=1)
        self.write("daemon", name="rpc.slow", timestamp_ms=3, level="info")
        self.write("daemon", name="rpc.slow", timestamp_ms=2, level="warn")
        with (self.root / "daemon/events-1.jsonl").open("a") as stream:
            stream.write('{"error_excerpt":"private')
        out, err = self.query("--level", "warn", "--summary")
        self.assertIn("error daemon rpc.failed", out)
        self.assertIn("warn daemon rpc.slow", out)
        self.assertNotIn("info", out)
        self.assertIn("1 malformed", err)
        self.assertNotIn("private", out + err)

    @patch("diagnostics.time.time", return_value=100)
    def test_filters_before_grouping(self, _clock):
        for stamp, provider, operation in (
            (39999, "codex", "ProbeProvider"),
            (40000, "codex", "ProbeProvider"),
            (41000, "codex", "Start"),
            (42000, "claude", "ProbeProvider"),
        ):
            self.write("daemon", name="rpc.slow", timestamp_ms=stamp,
                       provider=provider, operation=operation)
        out, err = self.query("--minutes", "1", "--operation", "ProbeProvider",
                              "--provider", "codex", "--summary")
        self.assertFalse(err)
        self.assertEqual(out.strip(), "1 info daemon rpc.slow ProbeProvider codex")


if __name__ == "__main__":
    unittest.main()
