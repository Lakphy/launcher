#!/usr/bin/env python3
"""Merge Launcher diagnostic segments locally, without printing error excerpts."""

import argparse
from collections import Counter
from datetime import datetime, timezone
import heapq
import json
from pathlib import Path
import sys
import time

DEBUG_LOGS = Path(__file__).resolve().parents[1] / "temp/logs"
LEVELS = ("info", "warn", "error")
IDS = ("request", "turn", "session", "runtime", "connection", "fetch_id", "run_id")
# Opt in to display fields. Detailed-mode excerpts and unknown fields stay local.
FIELDS = (
    "operation provider cause source elapsed_ms wait_ms handler_ms stage_ms fetch_ms retry_ms "
    "count cap recursive turn_count output_bytes http_status exit_code child_pid os_error io_kind "
    "sqlite_code file line dropped_queue dropped_writer window_ms renders inactive_renders "
    "desktop_ticks max_tick_gap_ms pulse_wakes pump_drains max_drain_us max_pending_events rpc_requests version os arch "
    "debug error_details cli_version resident_bytes"
).split()


def level(row):
    if row.get("level") in LEVELS:
        return row["level"]
    # Older segments predate explicit levels.
    name = row["name"]
    if name.endswith(("_failed", ".failed", ".panic", ".error")):
        return "error"
    return "warn" if row.get("cause") or name.endswith((".gap", "_timeout")) else "info"


def segments(roots):
    for root in roots:
        for child in ("", "desktop", "daemon", "manager"):
            directory = root / child
            if not directory.is_symlink():
                for path in directory.glob("events-*.jsonl"):
                    if not path.is_symlink() and path.is_file():
                        yield path


def rows(paths):
    skipped = unreadable = 0
    for path in paths:
        try:
            with path.open("rb") as stream:
                for line in stream:
                    try:
                        row = json.loads(line)
                        if not isinstance(row, dict) or not all(
                            isinstance(row.get(key), str) for key in ("name", "process")
                        ):
                            raise ValueError
                        stamp = row["timestamp_ms"]
                        if type(stamp) is not int or not 0 <= stamp < 253402300800000:
                            raise ValueError
                        yield row
                    except (ValueError, KeyError, RecursionError):
                        skipped += 1
        except OSError:
            unreadable += 1
    if skipped or unreadable:
        print(f"Skipped {skipped} malformed records and {unreadable} unreadable files.", file=sys.stderr)


def details(row):
    stamp = row["timestamp_ms"]
    when = datetime.fromtimestamp(stamp // 1000, timezone.utc)
    fields = [f"{k}={row[k]}" for k in FIELDS if k in row]
    resources = row.get("process_resources")
    if isinstance(resources, dict):
        for key in ("cpu_total_ms", "resident_bytes", "peak_rss_bytes"):
            if key in resources:
                fields.append(f"{key}={resources[key]}")
    fields.extend(f"{k}={str(row[k])[:8]}" for k in IDS if k in row)
    return (
        f"{when:%Y-%m-%d %H:%M:%S}.{stamp % 1000:03}Z {level(row):5} "
        f"{row['process']}[{row.get('pid', '?')}] #{row.get('sequence', '-')} "
        f"{row['name']} " + " ".join(fields)
    )


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--logs", type=Path, action="append", help="log root or role directory (repeatable)")
    parser.add_argument("--level", choices=LEVELS, default="info", help="minimum severity")
    parser.add_argument("--id", help="UUID or prefix from any correlation field")
    parser.add_argument("--name", default="", help="event name prefix")
    parser.add_argument("--minutes", type=int, help="only events in the past N minutes")
    parser.add_argument("--provider", help="only records naming this provider")
    parser.add_argument("--operation", help="only records naming this operation")
    parser.add_argument("--limit", type=int, default=60, help="last N events or most frequent N groups")
    parser.add_argument("--summary", action="store_true", help="group by level, process, event, operation, provider and cause")
    args = parser.parse_args(argv)
    if args.limit < 1:
        parser.error("--limit must be positive")
    if args.minutes is not None and args.minutes < 1:
        parser.error("--minutes must be positive")
    since = 0 if args.minutes is None else int(time.time() * 1000) - args.minutes * 60000
    prefix = args.id.lower() if args.id else None
    paths = sorted(set(segments(args.logs or [DEBUG_LOGS])))
    if not paths:
        parser.error("no Launcher log segments found, check --logs")
    selected = (
        row for row in rows(paths)
        if row["timestamp_ms"] >= since
        and LEVELS.index(level(row)) >= LEVELS.index(args.level)
        and row["name"].startswith(args.name)
        and (not args.provider or row.get("provider") == args.provider)
        and (not args.operation or row.get("operation") == args.operation)
        and (not prefix or any(str(row.get(k, "")).lower().startswith(prefix) for k in IDS))
    )
    if args.summary:
        groups = Counter(
            (level(row), row["process"], row["name"], str(row.get("operation", "")),
             str(row.get("provider", "")), str(row.get("cause", ""))) for row in selected
        )
        for group, count in groups.most_common(args.limit):
            print(f"{count:6}", *filter(None, group))
    else:
        # Bound memory by the requested result count, even during a noisy run.
        def order(row):
            seq = row.get("sequence")
            return row["timestamp_ms"], seq if type(seq) is int else 0

        for row in sorted(heapq.nlargest(args.limit, selected, key=order), key=order):
            print(details(row))


if __name__ == "__main__":
    main()
