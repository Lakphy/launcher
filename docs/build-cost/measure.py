"""Measure a macOS Cargo profile directory. Without a command, only read it."""

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile


def snapshot(root):
    """Count allocated blocks once per inode, including links between folders."""
    blocks = {}
    deps, incremental, objects = set(), set(), set()
    for directory, _, files in os.walk(root):
        relative = Path(directory).relative_to(root).parts
        for name in files:
            try:
                info = os.lstat(os.path.join(directory, name))
            except FileNotFoundError:  # A concurrent build may retire a file.
                continue
            key = info.st_dev, info.st_ino
            blocks[key] = info.st_blocks
            if relative[:1] == ("deps",):
                deps.add(key)
                if name.endswith(".rcgu.o"):
                    objects.add(key)
            elif relative[:1] == ("incremental",):
                incremental.add(key)

    def mib(keys):
        return round(sum(blocks[k] for k in keys) * 512 / 2**20, 3)

    return {
        "total_mib": mib(blocks),
        "deps_only_mib": mib(deps - incremental),
        "incremental_only_mib": mib(incremental - deps),
        "shared_mib": mib(deps & incremental),
        "other_mib": mib(blocks.keys() - deps - incremental),
        "deps_rcgu_mib": mib(objects),
        "deps_rcgu_inodes": len(objects),
    }


def measure(command):
    # The sampler runs outside the measured process group and CPU accounting.
    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp) / "time.txt"
        proc = subprocess.Popen(
            ["/usr/bin/time", "-l", "-o", report, *command],
            start_new_session=True,
        )
        peak_kib = samples = 0
        try:
            while proc.poll() is None:
                rows = subprocess.check_output(["ps", "-axo", "pgid=,rss="], text=True)
                rss = sum(
                    int(size) for group, size in map(str.split, rows.splitlines())
                    if int(group) == proc.pid
                )
                peak_kib = max(peak_kib, rss)
                samples += 1
                try:
                    proc.wait(timeout=0.11)
                except subprocess.TimeoutExpired:
                    continue
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGINT)
                proc.wait()
        timing = report.read_text().split()
        cpu = sum(float(timing[timing.index(k) - 1]) for k in ("user", "sys"))
        return {
            "exit": proc.returncode,
            "wall_s": float(timing[timing.index("real") - 1]),
            "cpu_s": round(cpu, 2),
            "group_peak_rss_mib": round(peak_kib / 1024, 1),
            "samples": samples,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    target = Path(os.environ.get("CARGO_TARGET_DIR") or "target")
    parser.add_argument(
        "--dir", type=Path, default=target / "debug",
        help="Profile directory to inspect. Does not redirect Cargo.",
    )
    parser.add_argument(
        "command", nargs=argparse.REMAINDER,
        help="Optional command, e.g. -- cargo build --locked -p launcher",
    )
    args = parser.parse_args()
    if args.command and (args.command[0] != "--" or len(args.command) == 1):
        parser.error("Use -- followed by the command to measure.")
    command = args.command[1:]
    if command and sys.platform != "darwin":
        parser.error("Command timing uses macOS /usr/bin/time -l.")
    if not command and not args.dir.is_dir():
        parser.error(f"No profile directory at {args.dir}")
    before = snapshot(args.dir)
    result = {"directory": str(args.dir), "before": before}
    if command:
        result.update(measure(command))
        after = snapshot(args.dir)
        result["after"] = after
        result["delta"] = {k: round(after[k] - before[k], 3) for k in before}
    print(json.dumps(result, indent=2))
    return result.get("exit", 0)


if __name__ == "__main__":
    sys.exit(main())
