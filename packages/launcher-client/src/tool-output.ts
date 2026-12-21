import type { LauncherClient } from "./client";

// Only expanded details mount a query. Keep large strings outside the session
// and let the query cache release them when the last detail closes.
export function toolOutputQuery(
  client: LauncherClient | null,
  scope: readonly [profile: string, connection: number],
  sessionId: string,
  outputId: string,
) {
  return {
    queryKey: ["daemon", ...scope, "tool-output", client?.daemonInfo?.epoch, sessionId, outputId],
    enabled: !!client && !!sessionId && !!outputId,
    retry: false,
    gcTime: 0,
    staleTime: Infinity,
    queryFn: async (): Promise<string | null> => {
      if (!client || !sessionId || !outputId) return null;
      const response = await client.request({ type: "readToolOutput", sessionId, outputId }, sessionId);
      if (response.type !== "toolOutput") throw new Error("Unexpected tool output response");
      return response.output;
    },
  };
}

// Keep layout bounded on both platforms. Adjust the shared page boundary
// for UTF-16 surrogate pairs and Windows newlines without splitting all lines.
const PAGE_SIZE = 10_000;

export function toolOutputPage(text: string, requested: number) {
  const pages = Math.max(1, Math.ceil(text.length / PAGE_SIZE));
  const index = Math.min(Math.max(0, requested), pages - 1);
  function boundary(position: number) {
    if (position <= 0 || position >= text.length) return position;
    const next = text.charCodeAt(position);
    if ((next >= 0xdc00 && next <= 0xdfff)
      || (next === 10 && text.charCodeAt(position - 1) === 13)) return position - 1;
    return position;
  }
  return {
    index,
    pages,
    text: text.slice(boundary(index * PAGE_SIZE), boundary((index + 1) * PAGE_SIZE)),
  };
}
