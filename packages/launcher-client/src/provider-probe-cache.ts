import type { ProviderKind, ProviderProbe } from './generated'

const CACHE_KEY = 'launcher.provider-probes.v1'
const CACHE_VERSION = 1
const CACHE_MAX_AGE = 30 * 24 * 60 * 60 * 1_000
const CACHE_MAX_ENTRIES_PER_SERVER = 16
const CACHE_MAX_SERVERS = 32

export const PROVIDER_PROBE_CACHE_STALE_TIME = 24 * 60 * 60 * 1_000

export type ProviderProbeResult = ProviderProbe & { version: string | null }

export interface CachedProviderProbe {
  binaryOverride: string | null
  data: ProviderProbeResult
  updatedAt: number
}

interface ProviderProbeCacheState {
  version: typeof CACHE_VERSION
  entries: Record<string, CachedProviderProbe>
}

type StorageLike = Pick<Storage, 'getItem' | 'setItem'>

export function readProviderProbeCache(
  storage: StorageLike | null,
  address: string,
  provider: ProviderKind,
  expectedBinaryOverride?: string | null,
  now = Date.now(),
): CachedProviderProbe | undefined {
  const state = readState(storage)
  const entry = state?.entries[entryKey(address, provider)]
  if (!entry || now - entry.updatedAt > CACHE_MAX_AGE) return undefined
  if (expectedBinaryOverride !== undefined && entry.binaryOverride !== expectedBinaryOverride) {
    return undefined
  }
  return entry
}

/** A daemon address and executable override do not identify an account.
 * Revalidate on reconnect with a light probe. A changed configuration also
 * invalidates the daemon's model cache even if the account is unchanged. */
export async function validatedProviderProbe(
  cached: CachedProviderProbe | undefined,
  detect: () => Promise<ProviderProbeResult>,
  now = Date.now(),
): Promise<ProviderProbeResult | undefined> {
  if (!cached?.data.instance_id || now - cached.updatedAt >= PROVIDER_PROBE_CACHE_STALE_TIME) {
    return undefined
  }
  const current = await detect()
  if (!current.installed) return current
  if (current.provider !== cached.data.provider ||
    current.path !== cached.data.path ||
    current.instance_id !== cached.data.instance_id ||
    current.catalog_source !== 'cached'
  ) return undefined
  return { ...cached.data, models: current.models, catalog_source: 'cached' }
}

export function writeProviderProbeCache(
  storage: StorageLike | null,
  serverKey: string,
  provider: ProviderKind,
  binaryOverride: string | null,
  data: ProviderProbeResult,
  now = Date.now(),
): void {
  if (!storage) return
  const state = readState(storage) ?? { version: CACHE_VERSION, entries: {} }
  const nextKey = entryKey(serverKey, provider)
  const fresh = Object.entries(state.entries).filter(
    ([key, entry]) => key !== nextKey && now - entry.updatedAt <= CACHE_MAX_AGE,
  )
  const byServer = new Map<string, [string, CachedProviderProbe][]>()
  for (const pair of fresh) {
    const owner = entryServerKey(pair[0])
    const list = byServer.get(owner) ?? []
    list.push(pair)
    byServer.set(owner, list)
  }
  // Keep every server isolated under its own per-server cap so connecting to
  // multiple servers never evicts another server's cached provider probes.
  const activeServers = [...byServer.entries()]
    .map(([owner, list]) => {
      list.sort(([, a], [, b]) => b.updatedAt - a.updatedAt)
      const cap = owner === serverKey ? CACHE_MAX_ENTRIES_PER_SERVER - 1 : CACHE_MAX_ENTRIES_PER_SERVER
      const trimmed = list.slice(0, cap)
      const latest = owner === serverKey ? now : (trimmed[0]?.[1].updatedAt ?? 0)
      return { owner, latest, trimmed }
    })
    .sort((a, b) => b.latest - a.latest)
    .slice(0, CACHE_MAX_SERVERS)
  const entries: Record<string, CachedProviderProbe> = {}
  for (const group of activeServers) {
    for (const [key, entry] of group.trimmed) entries[key] = entry
  }
  entries[nextKey] = { binaryOverride, data, updatedAt: now }
  try {
    storage.setItem(CACHE_KEY, JSON.stringify({ version: CACHE_VERSION, entries }))
  } catch {
    // A catalog cache is disposable; quota and privacy-mode failures are safe.
  }
}

export function clearProviderProbeCache(
  storage: StorageLike | null,
  serverKey: string,
): void {
  if (!storage) return
  const state = readState(storage)
  if (!state) return
  const prefix = `${serverKey}\u0000`
  const entries: Record<string, CachedProviderProbe> = {}
  let changed = false
  for (const [key, entry] of Object.entries(state.entries)) {
    if (key.startsWith(prefix)) {
      changed = true
    } else {
      entries[key] = entry
    }
  }
  if (!changed) return
  try {
    storage.setItem(CACHE_KEY, JSON.stringify({ version: CACHE_VERSION, entries }))
  } catch {
    // Ignore disposable cache write errors.
  }
}

// This cache is valid only for the current page lifetime.
const values = new Map<string, string>()
const volatileStorage: StorageLike = {
  getItem: (key) => values.get(key) ?? null,
  setItem: (key, value) => { values.set(key, value) },
}

export function browserProviderProbeStorage(): StorageLike | null {
  return typeof window === 'undefined' ? null : volatileStorage
}

function readState(storage: StorageLike | null): ProviderProbeCacheState | undefined {
  if (!storage) return undefined
  try {
    const parsed = JSON.parse(storage.getItem(CACHE_KEY) ?? 'null') as unknown
    if (!isRecord(parsed) || parsed.version !== CACHE_VERSION || !isRecord(parsed.entries)) {
      return undefined
    }
    const entries: Record<string, CachedProviderProbe> = {}
    for (const [key, value] of Object.entries(parsed.entries)) {
      if (isCachedProviderProbe(value)) entries[key] = value
    }
    return { version: CACHE_VERSION, entries }
  } catch {
    return undefined
  }
}

function isCachedProviderProbe(value: unknown): value is CachedProviderProbe {
  if (!isRecord(value) || typeof value.updatedAt !== 'number') return false
  if (value.binaryOverride !== null && typeof value.binaryOverride !== 'string') return false
  const data = value.data
  return isRecord(data)
    && typeof data.provider === 'string'
    && typeof data.installed === 'boolean'
    && (data.instance_id === undefined || typeof data.instance_id === 'string')
    && (data.path === null || typeof data.path === 'string')
    && Array.isArray(data.models)
    && Array.isArray(data.agent_presets)
    && (data.version === null || typeof data.version === 'string')
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function entryKey(serverKey: string, provider: ProviderKind): string {
  return `${serverKey}\u0000${provider}`
}

function entryServerKey(key: string): string {
  const separator = key.indexOf('\u0000')
  return separator < 0 ? key : key.slice(0, separator)
}
