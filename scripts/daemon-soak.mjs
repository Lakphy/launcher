// Read-only capacity sampler. No credentials, transcript data, paths or
// command lines enter the report. Sample a known, running manager and the
// dynamically discovered workers, providers, Git and terminal descendants.
import { execFileSync } from "node:child_process";
import { basename } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { parseArgs } from "node:util";
const { values } = parseArgs({
  options: {
    pid: { type: "string" },
    seconds: { type: "string", default: "1800" },
    interval: { type: "string", default: "10" },
  },
});
const pid = Number(values.pid),
  seconds = Number(values.seconds),
  interval = Number(values.interval);
assert(
  Number.isSafeInteger(pid) && pid > 1,
  "--pid must identify a running Launcher manager",
);
assert(Number.isSafeInteger(seconds) && seconds >= 1 && seconds <= 7 * 86400);
assert(Number.isSafeInteger(interval) && interval >= 1 && interval <= seconds);
const start = performance.now();
const timeseries = [];
function sample() {
  // Ignore transient children that exited between process snapshots.
  const output = execFileSync(
    "ps",
    ["-ax", "-o", "pid=,ppid=,rss=,pcpu=,comm="],
    {
      encoding: "utf8",
      env: { LC_ALL: "C", PATH: "/usr/bin:/bin" },
      timeout: 5000,
      maxBuffer: 16 * 1024 * 1024,
    },
  );
  const rows = new Map(),
    children = new Map();
  for (const line of output.split("\n")) {
    const match = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+([.\d]+)\s+(.+)$/.exec(line);
    if (!match) continue;
    const [, id, parent, rss, cpu, processName] = match;
    rows.set(+id, {
      rssKiB: +rss,
      cpu: +cpu,
      name: basename(processName.trim()),
    });
    if (!children.has(+parent)) children.set(+parent, []);
    children.get(+parent).push(+id);
  }
  const manager = rows.get(pid);
  assert(
    manager?.name === "launcher-manager",
    "manager exited or changed identity",
  );
  const stats = () => ({ processes: 0, rssKiB: 0, cpu: 0 });
  const sample = {
    schema: 1,
    time: new Date().toISOString(),
    manager: stats(),
    worker: stats(),
    otherChildren: stats(),
    total: stats(),
  };
  const todo = [pid],
    seen = new Set();
  while (todo.length) {
    const id = todo.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    const row = rows.get(id);
    const role =
      id === pid
        ? "manager"
        : row.name === "launcher-worker"
          ? "worker"
          : "otherChildren";
    for (const bucket of [sample[role], sample.total]) {
      bucket.processes++;
      bucket.rssKiB += row.rssKiB;
      bucket.cpu = Number((bucket.cpu + row.cpu).toFixed(2));
    }
    todo.push(...(children.get(id) ?? []));
  }
  timeseries.push(sample);
  console.log(JSON.stringify(sample));
}
for (let n = 0; n <= Math.floor(seconds / interval); n++) {
  await delay(Math.max(0, start + n * interval * 1000 - performance.now()));
  sample();
}
const summary = {
  schema: 1,
  samples: timeseries.length,
  seconds: (performance.now() - start) / 1000,
  withoutWorker: timeseries.filter((x) => !x.worker.processes).length,
};
for (const role of ["manager", "worker", "otherChildren", "total"]) {
  summary[role] = {};
  for (const field of ["cpu", "rssKiB", "processes"]) {
    const values = timeseries.map((s) => s[role][field]).sort((a, b) => a - b);
    const pct = (f) => values[Math.ceil(values.length * f) - 1];
    summary[role][field] = { p50: pct(0.5), p95: pct(0.95), max: pct(1) };
  }
}
console.log(JSON.stringify(summary));
