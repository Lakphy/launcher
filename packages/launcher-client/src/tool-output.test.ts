import { expect, test } from "bun:test";
import type { LauncherClient } from "./client";
import type { Command } from "./generated";
import { toolOutputPage, toolOutputQuery } from "./tool-output";

test("tool output waits for disclosure and reads from the owning session", async () => {
  const calls: Array<[Command, string]> = [];
  const client = {
    request(command: Command, sessionId: string) {
      calls.push([command, sessionId]);
      return { type: "toolOutput", output: "complete output" };
    },
  } as unknown as LauncherClient;
  const query = toolOutputQuery(client, ["profile", 1], "session", "blob");
  expect(calls).toEqual([]);
  expect(query.gcTime).toBe(0);
  expect(await query.queryFn()).toBe("complete output");
  expect(calls).toEqual([[{ type: "readToolOutput", sessionId: "session", outputId: "blob" }, "session"]]);
  for (const inactive of [
    toolOutputQuery(null, ["profile", 1], "session", "blob"),
    toolOutputQuery(client, ["profile", 1], "session", ""),
    toolOutputQuery(client, ["profile", 1], "", "blob"),
  ]) {
    expect(inactive.enabled).toBe(false);
    expect(await inactive.queryFn()).toBeNull();
  }
  expect(calls).toHaveLength(1);
});

test("daemon, connection, epoch, session and output all isolate cached text", () => {
  const daemonInfo = { epoch: "first" };
  const client = { daemonInfo } as unknown as LauncherClient;
  const key = (host = "one", connection = 1, session = "task", output = "key") =>
    toolOutputQuery(client, [host, connection], session, output).queryKey;
  const initial = key();
  expect(key("two")).not.toEqual(initial);
  expect(key("one", 2)).not.toEqual(initial);
  expect(key("one", 1, "other")).not.toEqual(initial);
  expect(key("one", 1, "task", "another")).not.toEqual(initial);
  daemonInfo.epoch = "replacement";
  expect(key()).not.toEqual(initial);
});

test("a missing output or failed read leaves the preview available", async () => {
  const item = Object.freeze({ output: "summary…", output_ref: "blob" });
  for (const request of [
    async () => ({ type: "toolOutput", output: null }),
    async () => ({ type: "ack" }),
    async () => { throw new Error("disconnected"); },
  ]) {
    const client = { request } as unknown as LauncherClient;
    const query = toolOutputQuery(client, ["host", 1], "task", item.output_ref);
    expect(query.retry).toBe(false);
    const output = await query.queryFn().catch(() => null);
    expect(output ?? item.output).toBe("summary…");
  }
});

test("output pages preserve emoji, Windows line endings and every character", () => {
  const text = "a".repeat(9999) + "🙂" + "b".repeat(9998) + "\r\n" + "末尾";
  const pages = [0, 1, 2].map((i) => toolOutputPage(text, i));
  expect(pages[0]?.text).toBe("a".repeat(9999));
  expect(pages[1]?.text).toBe("🙂" + "b".repeat(9998));
  expect(pages[2]?.text).toBe("\r\n末尾");
  expect(pages.map((page) => page.text).join("")).toBe(text);
  expect(toolOutputPage("summary", 20)).toEqual({ text: "summary", index: 0, pages: 1 });
});
