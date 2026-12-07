import { useSyncExternalStore } from 'react'
import type { ProviderKind } from '@launcher/client'

export interface FavoriteModelEntry {
  provider: ProviderKind
  modelId: string
}

const STORAGE_KEY = 'launcher.favorite-models'
const listeners = new Set<() => void>()

let cachedRaw: string | null | undefined = undefined
let cachedEntries: readonly FavoriteModelEntry[] = []

function parseFavorites(raw: string | null): readonly FavoriteModelEntry[] {
  if (!raw) return []
  try {
    const parsed: unknown = JSON.parse(raw)
    if (!Array.isArray(parsed)) return []
    const entries: FavoriteModelEntry[] = []
    const seen = new Set<string>()
    for (const item of parsed) {
      let provider: string | null = null
      let modelId: string | null = null
      if (typeof item === 'string') {
        const sep = item.indexOf(':')
        if (sep > 0 && sep < item.length - 1) {
          provider = item.slice(0, sep)
          modelId = item.slice(sep + 1)
        }
      } else if (item && typeof item === 'object') {
        const record = item as { provider?: unknown; modelId?: unknown }
        if (typeof record.provider === 'string' && typeof record.modelId === 'string') {
          provider = record.provider
          modelId = record.modelId
        }
      }
      if (!provider || !modelId) continue
      const key = `${provider}:${modelId}`
      if (seen.has(key)) continue
      seen.add(key)
      entries.push({ provider: provider as ProviderKind, modelId })
    }
    return entries
  } catch {
    return []
  }
}

function readSnapshot(): readonly FavoriteModelEntry[] {
  if (typeof window === 'undefined') return cachedEntries
  let raw: string | null = null
  try {
    raw = window.localStorage.getItem(STORAGE_KEY)
  } catch {
    return cachedEntries
  }
  if (raw !== cachedRaw) {
    cachedRaw = raw
    cachedEntries = parseFavorites(raw)
  }
  return cachedEntries
}

function emit() {
  for (const listener of listeners) listener()
}

if (typeof window !== 'undefined') {
  window.addEventListener('storage', (event) => {
    if (event.key === STORAGE_KEY) {
      cachedRaw = undefined
      emit()
    }
  })
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export function isFavoriteModel(
  entries: readonly FavoriteModelEntry[],
  provider: ProviderKind,
  modelId: string,
): boolean {
  return entries.some((entry) => entry.provider === provider && entry.modelId === modelId)
}

export function toggleFavoriteModel(provider: ProviderKind, modelId: string): void {
  const current = readSnapshot()
  const exists = isFavoriteModel(current, provider, modelId)
  const next = exists
    ? current.filter((entry) => !(entry.provider === provider && entry.modelId === modelId))
    : [...current, { provider, modelId }]
  const serialized = JSON.stringify(next)
  cachedRaw = serialized
  cachedEntries = next
  try {
    window.localStorage.setItem(STORAGE_KEY, serialized)
  } catch {
    // ignore quota / private-mode errors
  }
  emit()
}

export function useFavoriteModels(): readonly FavoriteModelEntry[] {
  return useSyncExternalStore(subscribe, readSnapshot, () => [])
}
