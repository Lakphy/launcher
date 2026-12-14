// Place a latency shim below TLS. Pair each small request with a WebSocket
// ping on the same connection, including the manager, TLS and both TCP hops.
// No changes to system networking and no connection outside loopback.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { createServer, connect } from "node:net";

export async function measureNetwork(Ws, address, token, protocolVersion) {
  assert.equal(new URL(address).hostname, "127.0.0.1");
  const target = Number(new URL(address).port);
  for (const rtt of [40, 100]) {
    const proxy = createServer((local) => {
      const remote = connect(target, "127.0.0.1");
      for (const [input, output] of [
        [local, remote],
        [remote, local],
      ]) {
        input.setNoDelay(true);
        input.on("data", (data) =>
          setTimeout(() => {
            if (!output.destroyed) output.write(data);
          }, rtt / 2),
        );
        input.on("error", () => input.destroy());
        input.on("close", () => output.destroy());
      }
    });
    proxy.listen(0, "127.0.0.1");
    await once(proxy, "listening");
    const sessions = [];
    try {
      const uri = "wss://127.0.0.1:" + proxy.address().port + "/v1";
      const next = (ws, event) =>
        once(ws, event, { signal: AbortSignal.timeout(5000) });
      await Promise.all(
        Array.from({ length: 8 }, async () => {
          const ws = new Ws(uri);
          sessions.push(ws);
          await next(ws, "open");
          const hello = next(ws, "message");
          ws.send(
            JSON.stringify({
              type: "hello",
              token,
              protocolVersion,
              clientId: randomUUID(),
              resumeFrom: [],
            }),
          );
          assert.equal(JSON.parse((await hello)[0]).type, "hello");
        }),
      );
      for (let round = 1; round <= 3; round++) {
        const samples = [],
          baseline = [];
        await Promise.all(
          sessions.map(async (ws) => {
            for (let i = -3; i < 125; i++) {
              const requestId = randomUUID();
              const req = JSON.stringify({
                type: "request",
                requestId,
                sessionId: randomUUID(),
                runtimeId: randomUUID(),
                command: { type: "getSettings" },
              });
              const begin = performance.now();
              let ping = 0;
              const pong = next(ws, "pong").then(([buffer]) => {
                ping = performance.now() - begin;
                assert.equal(buffer.toString(), requestId);
              });
              const reply = next(ws, "message").then(([buffer]) => {
                const elapsed = performance.now() - begin;
                const response = JSON.parse(buffer);
                assert.equal(response.requestId, requestId);
                assert.equal(response.outcome.status, "ok");
                if (i >= 0) samples.push(elapsed);
              });
              ws.ping(requestId);
              ws.send(req);
              await Promise.all([pong, reply]);
              if (i >= 0) baseline.push(ping);
            }
          }),
        );
        const summarize = (values) => {
          values.sort((a, b) => a - b);
          const pct = (q) =>
            Number(values[Math.ceil(values.length * q) - 1].toFixed(3));
          return { p50: pct(0.5), p95: pct(0.95), p99: pct(0.99) };
        };
        const rpc = summarize(samples);
        const echo = summarize(baseline);
        const difference = Number((rpc.p95 - echo.p95).toFixed(3));
        console.log(
          JSON.stringify({
            metric: "managed.wss.simulated",
            unit: "ms",
            rtt,
            round,
            connections: 8,
            n: samples.length,
            rpc,
            echo,
            difference,
          }),
        );
        assert.equal(samples.length, 1000);
        assert(
          difference <= 15,
          "excess RPC latency over same-socket Ping/Pong",
        );
      }
    } finally {
      for (const ws of sessions) ws.terminate();
      proxy.close();
    }
  }
}
