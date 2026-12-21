import { expect, test } from "bun:test";

import type { LauncherClient } from "./client";
import type { Command, SubagentRecord } from "./generated";
import {
  firstSubagentPage,
  subagentHistoryQuery,
  subagentNavigation,
  supportsSubagentHistory,
} from "./subagent-history";

function record(id: number): SubagentRecord {
  return {
    id, runtimeId: "run-" + id, outputBytes: 15,
    item: {
      key: { kind: "subagent", providerId: "child" }, title: "Review",
      status: "completed", background: true, canStop: false, controlId: null,
      startedAtMs: 20, updatedAtMs: 24, durationMs: 4, exitCode: null,
      detail: null, command: null, cwd: null, output: null, outputTruncated: false,
      role: null, model: null, parentId: null, originActivityId: null,
    },
  };
}

test("history only needs the owning session, and uses exact server offsets for UTF-8 pages", async () => {
  const commands: Command[] = [];
  const client = {
    request(command: Command, sessionId: string) {
      expect(sessionId).toBe("session");
      commands.push(command);
      if (command.type === "listSubagents") {
        return { type: "subagentHistory", entries: [record(30)], nextBefore: 30 };
      }
      if (command.type === "readSubagentOutput") {
        const text = command.offset === 0 ? "记录" : command.offset === 6 ? "子" : "代理";
        return { type: "subagentOutput", text, nextOffset: [6, 9, null][commands.length - 2], totalBytes: 15 };
      }
      throw new Error("Unexpected command");
    },
  } as unknown as LauncherClient;
  const load = (page: typeof firstSubagentPage) =>
    subagentHistoryQuery(client, ["host", 1], "session", page).queryFn();
  const older = subagentNavigation(firstSubagentPage, await load(firstSubagentPage)).next!;
  expect(older.before).toEqual([30]);
  let page = { ...older, record: record(17) };
  let full = "";
  for (;;) {
    const data = await load(page);
    if (data.type !== "subagentOutput") throw new Error("Missing output");
    full += data.text;
    const next = subagentNavigation(page, data).next;
    if (!next) break;
    page = { ...next, record: page.record };
  }
  expect(full).toBe("记录子代理");
  const nav = subagentNavigation(page);
  expect(nav.previous?.offsets).toEqual([6]);
  expect(nav.list).toEqual(older);
  expect(commands).toEqual([
    { type: "listSubagents", sessionId: "session", before: null },
    ...[0, 6, 9].map((offset) => ({ type: "readSubagentOutput" as const, sessionId: "session", id: 17, offset })),
  ]);
});

test("capabilities and page keys isolate hosts, reconnects, sessions and reused provider ids", () => {
  const info = { epoch: "epoch", capabilities: [] as string[] };
  const client = { daemonInfo: info } as unknown as LauncherClient;
  expect(supportsSubagentHistory(null)).toBe(false);
  expect(supportsSubagentHistory(client)).toBe(false);
  info.capabilities.push("subagentHistory");
  expect(supportsSubagentHistory(client)).toBe(true);
  const key = (id: number, sessionId = "s", host = "host", connection = 1) =>
    subagentHistoryQuery(client, [host, connection], sessionId, { ...firstSubagentPage, record: record(id) }).queryKey;
  const first = key(1);
  expect(key(2)).not.toEqual(first);
  expect(key(1, "other")).not.toEqual(first);
  expect(key(1, "s", "other")).not.toEqual(first);
  expect(key(1, "s", "host", 2)).not.toEqual(first);
  info.epoch = "replacement";
  expect(key(1)).not.toEqual(first);
});
