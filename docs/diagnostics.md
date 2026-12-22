# Investigating Launcher problems

Run the reader from the checkout with Python 3. It reads local JSONL segments,
prints UTC times, and omits free-form error excerpts. It sends nothing over
the network. With no arguments it shows the last 60 events under `temp/logs`.

```sh
python3 scripts/diagnostics.py --level warn --minutes 15 --summary
python3 scripts/diagnostics.py --level warn --limit 20
python3 scripts/diagnostics.py --provider codex --operation ProbeProvider
python3 scripts/diagnostics.py --name desktop.prompt
python3 scripts/diagnostics.py --id 1234abcd
python3 scripts/diagnostics.py --name performance.window --limit 6
```

The minimum level is inclusive. Start with warnings and errors, then remove
the level filter and replace `1234abcd` with an ID from the incident to see
the surrounding steps. The reader shows the first eight characters of each
UUID and accepts a longer prefix or the full UUID to resolve collisions.
It estimates severity for older segments without a level and reports skipped
malformed records to stderr.

For an installed macOS app, pass its log directory. For a managed service,
set `INSTANCE` to its instance directory. Repeat `--logs` to merge roots.
A remote daemon keeps its logs on the remote machine.

```sh
python3 scripts/diagnostics.py --logs "$HOME/Library/Application Support/Launcher/logs" --level warn
python3 scripts/diagnostics.py --logs "$INSTANCE/logs" --logs "$INSTANCE/data/logs" --name manager
```

## Trace a slow or missing reply

1. Find `desktop.prompt_accepted` or a queued or blocked prompt. Follow
   `turn` for a submitted message, `session` for its conversation, and
   `runtime` for one provider process. Autonomous turns may lack a submitted
   turn ID. Preparation and queueing can happen before the runtime starts.
2. Use `request` to match an RPC on both ends. Compare the client's
   `elapsed_ms` with the daemon's `wait_ms` plus `elapsed_ms`. A long wait
   points to queueing. A long handler time points to work inside the daemon.
   A client timeout alone does not establish whether a write succeeded.
   Fast reads, autosaves and individual terminal keystrokes normally leave
   no success record.
3. Check `provider.prompt_dispatched` and `provider.turn_started`. The latter
   measures time since submission on the daemon when known. From that start,
   `provider.first_output` measures time to the first text or reasoning,
   while `provider.first_text` measures time to the first nonempty text.
   A tool or approval can precede both.
4. `provider.first_text_committed` measures time from daemon submission
   through the first text batch. Its `wait_ms` covers the session lock and
   `stage_ms` covers batch work after acquiring it. `desktop.first_text`
   measures from the desktop's prompt echo to processing the first text.
   It cannot tell when a frame reached the display.
5. Look for completion, cancellation, parking, a failed turn, or
   `provider.process_exited` with `cause=turn_interrupted`. The maintenance
   check can report `provider.turn_quiet` once per submission after at least
   five minutes of inactivity. Check for pending permissions, user input
   and background work before diagnosing a hang.

## Other symptoms

| Symptom | Evidence to inspect |
| --- | --- |
| Startup stalls | Compare `process.start`, `daemon.serving`, `desktop.supervisor_ready` and `desktop.window_ready`. Check the operation on `daemon.failed` and the child PID on `daemon.child_exited`. |
| Disconnections | Follow `connection` across client and daemon. It identifies the Hello client and can span reconnects. Check `connection.failed`, `connection.retry_scheduled`, replay gaps and `rpc.overloaded`. Retry logs are sampled. |
| Missing saves | Inspect `storage.load_failed`, `storage.commit_failed`, `provider.writer_failed` and `provider.writer_stalled`. Use `sqlite_code`, `io_kind` and `os_error` when present. See [local recovery](../README.md#local-diagnostics) for unsent work. |
| Stale quota | Filter by `fetch_id`. A `quota.fetch_failed` may carry a cause, HTTP status or exit code, consecutive failure count and retry delay. Look for `quota.fetch_recovered`. A quota failure alone says nothing conclusive about chat availability. |
| Shared terminal problems | Check `terminal.replay_gap`, `terminal.read_failed`, `terminal.lease_expired` and `terminal.exited` for the affected runtime. |
| Managed updates | Follow the original `request` from `desktop.service_query` to `manager.update_phase`. Check `manager.gateway_warning`, `manager.worker_exited` and `manager.worker_retry` for service interruptions. |
| Unresponsive desktop | Check `performance.window` for pump time, backlog, CPU and memory. A gap of at least five seconds between desktop ticks or a window with no ticks raises a warning. System sleep or suspension can also produce gaps. See [performance measurements](performance.md). |

Web and mobile use the local console for transport failures and recoveries.
Each client limits a given event name to once per ten seconds. Match the
request or connection UUID to daemon records when available. Console
retention depends on the platform.

## Check for gaps before drawing conclusions

Use `run_id` and `sequence` for writer order within one process. Timestamps
come from the producing host and can differ across machines. After queue
overflow or a write failure, `diagnostics.loss` and `performance.window`
report cumulative counts for that run. If the log directory stays unwritable,
check stderr for a storage warning. Very early startup failures can also
precede the writer. An abrupt exit can lose the last events. Check native
crash reports if the process disappeared without a shutdown record.

Default records contain operational metadata. Review identifiers and timing
before sharing. The optional `LAUNCHER_LOG_ERROR_DETAILS=1` mode can write
private text to disk. Leave it disabled unless a controlled local reproduction
requires it. Never share draft or input recovery files as diagnostic logs.
