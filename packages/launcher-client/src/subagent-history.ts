import type { LauncherClient } from "./client";
import type { ResponsePayload, SubagentRecord } from "./generated";

export function supportsSubagentHistory(client: LauncherClient | null): boolean {
  return client?.daemonInfo?.capabilities.includes("subagentHistory") === true;
}

// History is independent of live background work. The same provider id can
// recur after a restart, so page by durable record id and never offer controls.
export interface SubagentPage {
  before: number[];
  record?: SubagentRecord;
  offsets: number[];
}

export const firstSubagentPage: SubagentPage = { before: [], offsets: [] };
type Result = Extract<ResponsePayload, { type: "subagentHistory" | "subagentOutput" }>;

export function subagentHistoryQuery(
  client: LauncherClient,
  scope: readonly [profile: string, connection: number],
  sessionId: string,
  page: SubagentPage,
) {
  const id = page.record?.id;
  const cursor = id === undefined ? page.before.at(-1) ?? null : page.offsets.at(-1) ?? 0;
  return {
    queryKey: ["daemon", ...scope, "subagent-history", client.daemonInfo?.epoch, sessionId, id ?? null, cursor],
    // Drop old pages, including the possibly very large output strings. Only
    // keep the server's cursors so backwards navigation works across UTF-8.
    gcTime: 0,
    retry: false,
    staleTime: Infinity,
    queryFn: async (): Promise<Result> => {
      if (id === undefined) {
        const result = await client.request({ type: "listSubagents", sessionId, before: cursor }, sessionId);
        if (result.type !== "subagentHistory") throw new Error("Invalid subagent history");
        return result;
      }
      const result = await client.request({
        type: "readSubagentOutput", sessionId, id, offset: cursor ?? 0,
      }, sessionId);
      if (result.type !== "subagentOutput") throw new Error("Invalid subagent output");
      return result;
    },
  };
}

export function subagentNavigation(page: SubagentPage, result?: Result) {
  const field = page.record ? "offsets" : "before";
  const cursors = page[field];
  const next = result?.type === "subagentHistory" ? result.nextBefore : result?.nextOffset;
  return {
    number: cursors.length + 1,
    previous: cursors.length ? { ...page, [field]: cursors.slice(0, -1) } : null,
    next: next == null ? null : { ...page, [field]: [...cursors, next] },
    list: { before: page.before, offsets: [] } as SubagentPage,
  };
}
