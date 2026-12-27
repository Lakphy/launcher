import { LauncherClient, type LauncherClientOptions } from './client';
import { DaemonLink, type DaemonLinkOptions, type DaemonLinkSnapshot } from './daemon-link';

export type ServerKey = string;

/**
 * UI-agnostic per-server store container. Clients use this to keep mutable
 * per-server runtime state (subscriptions, save queues, timers, pending
 * steers) partitioned by `ServerKey` so switching focus never wipes another
 * server's live state, while disconnecting one server disposes only its bucket.
 */
export class ServerScopeMap<T> {
  private readonly buckets = new Map<ServerKey, T>();

  get size(): number {
    return this.buckets.size;
  }

  get(key: ServerKey): T | undefined {
    return this.buckets.get(key);
  }

  has(key: ServerKey): boolean {
    return this.buckets.has(key);
  }

  getOrCreate(key: ServerKey, factory: () => T): T {
    let bucket = this.buckets.get(key);
    if (bucket === undefined) {
      bucket = factory();
      this.buckets.set(key, bucket);
    }
    return bucket;
  }

  keys(): ServerKey[] {
    return [...this.buckets.keys()];
  }

  values(): T[] {
    return [...this.buckets.values()];
  }

  dispose(key: ServerKey, teardown?: (value: T) => void): boolean {
    const bucket = this.buckets.get(key);
    if (bucket === undefined) return false;
    this.buckets.delete(key);
    teardown?.(bucket);
    return true;
  }

  disposeAll(teardown?: (value: T, key: ServerKey) => void): void {
    if (this.buckets.size === 0) return;
    const entries = [...this.buckets.entries()];
    this.buckets.clear();
    for (const [key, value] of entries) {
      teardown?.(value, key);
    }
  }
}

export interface ServerConnectionEntry {
  readonly key: ServerKey;
  readonly client: LauncherClient;
  readonly link: DaemonLink;
  snapshot: DaemonLinkSnapshot;
}

export interface OpenServerOptions {
  key: ServerKey;
  client: LauncherClientOptions;
  link?: Omit<DaemonLinkOptions, 'client' | 'active'>;
}

export type ServerRegistryListener = (entries: ReadonlyMap<ServerKey, ServerConnectionEntry>) => void;

/**
 * UI-agnostic multi-server connection pool keyed by stable `ServerKey`.
 * Each server owns its own `LauncherClient` and `DaemonLink`; opening a new
 * server never closes existing ones, and foreground/background transitions fan
 * out across all connected servers.
 */
export class ServerRegistry {
  private readonly entries = new Map<ServerKey, {
    entry: ServerConnectionEntry;
    unsubscribe: () => void;
  }>();
  private readonly listeners = new Set<ServerRegistryListener>();
  private active: boolean;

  constructor(active = true) {
    this.active = active;
  }

  get size(): number {
    return this.entries.size;
  }

  get(key: ServerKey): ServerConnectionEntry | undefined {
    return this.entries.get(key)?.entry;
  }

  has(key: ServerKey): boolean {
    return this.entries.has(key);
  }

  keys(): ServerKey[] {
    return [...this.entries.keys()];
  }

  snapshot(): ReadonlyMap<ServerKey, ServerConnectionEntry> {
    const map = new Map<ServerKey, ServerConnectionEntry>();
    for (const [key, item] of this.entries) map.set(key, item.entry);
    return map;
  }

  subscribe(listener: ServerRegistryListener): () => void {
    this.listeners.add(listener);
    listener(this.snapshot());
    return () => {
      this.listeners.delete(listener);
    };
  }

  /**
   * Open and supervise a connection for `key`. If a connection already exists
   * for `key`, returns the existing handle without creating a duplicate socket.
   */
  open(options: OpenServerOptions): ServerConnectionEntry {
    const existing = this.entries.get(options.key);
    if (existing) return existing.entry;

    const client = new LauncherClient(options.client);
    const link = new DaemonLink({
      ...options.link,
      client,
      active: this.active,
    });
    const entry: ServerConnectionEntry = {
      key: options.key,
      client,
      link,
      snapshot: link.state,
    };
    const unsubscribe = link.subscribe((snapshot) => {
      entry.snapshot = snapshot;
      this.emit();
    });
    this.entries.set(options.key, { entry, unsubscribe });
    void link.open();
    this.emit();
    return entry;
  }

  /** Disconnect and remove only `key`, leaving every other server untouched. */
  close(key: ServerKey): boolean {
    const item = this.entries.get(key);
    if (!item) return false;
    this.entries.delete(key);
    item.unsubscribe();
    item.entry.link.close();
    this.emit();
    return true;
  }

  closeAll(): void {
    if (this.entries.size === 0) return;
    const items = [...this.entries.values()];
    this.entries.clear();
    for (const item of items) {
      item.unsubscribe();
      item.entry.link.close();
    }
    this.emit();
  }

  setActive(active: boolean): void {
    if (this.active === active) return;
    this.active = active;
    for (const item of this.entries.values()) {
      item.entry.link.setActive(active);
    }
  }

  private emit(): void {
    const current = this.snapshot();
    for (const listener of this.listeners) listener(current);
  }
}
