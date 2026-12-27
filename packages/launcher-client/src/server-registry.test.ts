import { describe, expect, test } from 'vitest';
import { LauncherClient, type WebSocketLike } from './client';
import { ComposerDraftWriter } from './composer-drafts';
import { hostFileOwner } from './host-files';
import {
  clearProviderProbeCache,
  readProviderProbeCache,
  writeProviderProbeCache,
  type ProviderProbeResult,
} from './provider-probe-cache';
import { ServerRegistry, ServerScopeMap } from './server-registry';

class FakeSocket implements WebSocketLike {
  readyState = 0;
  sent: string[] = [];
  closed = false;
  private listeners = new Map<string, Set<(event: any) => void>>();

  addEventListener(type: any, listener: any): void {
    const set = this.listeners.get(type) ?? new Set();
    set.add(listener);
    this.listeners.set(type, set);
  }

  removeEventListener(type: any, listener: any): void {
    this.listeners.get(type)?.delete(listener);
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(code?: number, reason?: string): void {
    if (this.closed) return;
    this.closed = true;
    this.readyState = 3;
    this.emit('close', { code, reason });
  }

  open(): void {
    this.readyState = 1;
    this.emit('open', {});
  }

  receive(payload: unknown): void {
    this.emit('message', { data: JSON.stringify(payload) });
  }

  private emit(type: string, event: any): void {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }
}

describe('multi-server SDK foundations', () => {
  test('LauncherClient pins and validates storeId on handshake and rejects mismatches', async () => {
    const sockets: FakeSocket[] = [];
    const observedStores: string[] = [];
    const client = new LauncherClient({
      address: 'ws://127.0.0.1:34123',
      token: 'secret',
      onStoreId: (id) => observedStores.push(id),
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
    });

    const first = client.connect();
    const s0 = sockets[0]!;
    s0.open();
    const firstHello = JSON.parse(s0.sent[0]!);
    expect(firstHello.expectedStoreId).toBeUndefined();
    s0.receive({
      type: 'hello',
      protocolVersion: 9,
      daemonVersion: '0.7.4',
      storeId: '11111111-1111-4111-8111-111111111111',
      epoch: 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
      capabilities: ['daemonInfo'],
    });
    await first;
    expect(client.daemonInfo?.storeId).toBe('11111111-1111-4111-8111-111111111111');
    expect(observedStores).toEqual(['11111111-1111-4111-8111-111111111111']);
    expect(hostFileOwner(client)).toBe('store:11111111-1111-4111-8111-111111111111');

    client.disconnect();

    const second = client.connect();
    const s1 = sockets[1]!;
    s1.open();
    const secondHello = JSON.parse(s1.sent[0]!);
    expect(secondHello.expectedStoreId).toBe('11111111-1111-4111-8111-111111111111');
    s1.receive({
      type: 'hello',
      protocolVersion: 9,
      daemonVersion: '0.7.4',
      storeId: '22222222-2222-4222-8222-222222222222',
      epoch: 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
    });
    await expect(second).rejects.toThrow('The remote store identity has changed');
  });

  test('ComposerDraftWriter rejects saving onto a different host owner', async () => {
    const hostA = {
      daemonInfo: { storeId: 'store-a', capabilities: ['conditionalDrafts'] },
      async request() {
        return { type: 'ack' };
      },
    } as unknown as LauncherClient;
    const hostB = {
      daemonInfo: { storeId: 'store-b', capabilities: ['conditionalDrafts'] },
      async request() {
        return { type: 'ack' };
      },
    } as unknown as LauncherClient;

    const writer = new ComposerDraftWriter({ type: 'session', sessionId: 'same-id' });
    expect(await writer.save(hostA, { text: 'from A', attachments: [] })).toBe('saved');
    await expect(writer.save(hostB, { text: 'from B', attachments: [] })).rejects.toThrow(
      'Draft writer belongs to a different host',
    );
  });

  test('provider probe cache isolates per-server limits and supports per-server clear', () => {
    const store = new Map<string, string>();
    const storage = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => { store.set(k, v); },
    };
    const makeProbe = (provider: ProviderProbeResult['provider'], id: string): ProviderProbeResult => ({
      provider,
      installed: true,
      instance_id: id,
      path: `/usr/bin/${provider}`,
      models: [],
      agent_presets: [],
      version: '1.0.0',
    });
    const providers: ProviderProbeResult['provider'][] = [
      'amp', 'antigravity', 'claude', 'codex', 'cursor', 'deepSeek',
      'fx', 'openCode', 'grok', 'kimi', 'ohMyPi', 'pi',
    ];
    for (const server of ['server-a', 'server-b', 'server-c']) {
      for (const provider of providers) {
        writeProviderProbeCache(storage, server, provider, null, makeProbe(provider, server), 1000);
      }
    }
    // 3 servers * 12 providers = 36 entries (> old global cap of 32), none evicted.
    expect(readProviderProbeCache(storage, 'server-a', 'codex', null, 1000)?.data.instance_id).toBe('server-a');
    expect(readProviderProbeCache(storage, 'server-b', 'codex', null, 1000)?.data.instance_id).toBe('server-b');
    expect(readProviderProbeCache(storage, 'server-c', 'codex', null, 1000)?.data.instance_id).toBe('server-c');

    clearProviderProbeCache(storage, 'server-b');
    expect(readProviderProbeCache(storage, 'server-a', 'codex', null, 1000)).toBeDefined();
    expect(readProviderProbeCache(storage, 'server-b', 'codex', null, 1000)).toBeUndefined();
    expect(readProviderProbeCache(storage, 'server-c', 'codex', null, 1000)).toBeDefined();
  });

  test('ServerRegistry manages simultaneous servers independently', async () => {
    const sockets = new Map<string, FakeSocket>();
    const registry = new ServerRegistry(true);

    const a = registry.open({
      key: 'srv-a',
      client: {
        address: 'ws://127.0.0.1:41001',
        token: 'tok-a',
        webSocketFactory: () => {
          const s = new FakeSocket();
          sockets.set('srv-a', s);
          return s;
        },
      },
    });
    const b = registry.open({
      key: 'srv-b',
      client: {
        address: 'ws://127.0.0.1:41002',
        token: 'tok-b',
        webSocketFactory: () => {
          const s = new FakeSocket();
          sockets.set('srv-b', s);
          return s;
        },
      },
    });

    // Opening the same key returns the existing handle without creating a second socket.
    expect(registry.open({ key: 'srv-a', client: { address: 'ws://127.0.0.1:41001', token: 'tok-a' } })).toBe(a);
    expect(registry.size).toBe(2);

    const pairs: [string, string][] = [
      ['srv-a', '11111111-1111-4111-8111-111111111111'],
      ['srv-b', '22222222-2222-4222-8222-222222222222'],
    ];
    for (const [key, storeId] of pairs) {
      const sock = sockets.get(key)!;
      sock.open();
      sock.receive({
        type: 'hello',
        protocolVersion: 9,
        daemonVersion: '0.7.4',
        storeId,
        epoch: storeId,
      });
    }
    await Promise.resolve();
    await Promise.resolve();
    expect(a.client.connected).toBe(true);
    expect(b.client.connected).toBe(true);

    // Closing A leaves B online.
    expect(registry.close('srv-a')).toBe(true);
    expect(registry.size).toBe(1);
    expect(a.client.connected).toBe(false);
    expect(b.client.connected).toBe(true);

    registry.closeAll();
    expect(registry.size).toBe(0);
    expect(b.client.connected).toBe(false);
  });

  test('ServerScopeMap isolates per-server buckets and disposes them independently', () => {
    const disposed: string[] = [];
    const scopes = new ServerScopeMap<{ id: string; sessions: Set<string> }>();
    const a = scopes.getOrCreate('srv-a', () => ({ id: 'a', sessions: new Set(['same']) }));
    const b = scopes.getOrCreate('srv-b', () => ({ id: 'b', sessions: new Set(['same']) }));
    expect(scopes.getOrCreate('srv-a', () => ({ id: 'dup', sessions: new Set() }))).toBe(a);
    expect(a).not.toBe(b);
    expect(scopes.size).toBe(2);

    expect(scopes.dispose('srv-a', (bucket) => disposed.push(bucket.id))).toBe(true);
    expect(disposed).toEqual(['a']);
    expect(scopes.has('srv-a')).toBe(false);
    expect(scopes.get('srv-b')).toBe(b);

    scopes.disposeAll((bucket) => disposed.push(bucket.id));
    expect(disposed).toEqual(['a', 'b']);
    expect(scopes.size).toBe(0);
  });
});
