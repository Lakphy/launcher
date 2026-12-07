import { useSyncExternalStore } from 'react'
import type { ProviderKind } from '@launcher/client'

export type SettingsPageId =
  | 'general'
  | 'appearance'
  | 'daemon'
  | 'usage'
  | 'quota'
  | `provider-${ProviderKind}`

export const PROVIDER_KINDS: readonly ProviderKind[] = [
  'amp',
  'antigravity',
  'claude',
  'codex',
  'cursor',
  'deepSeek',
  'fx',
  'openCode',
  'grok',
  'kimi',
  'ohMyPi',
  'pi',
] as const

const STATIC_SETTINGS_PAGES = new Set<string>([
  'general',
  'appearance',
  'daemon',
  'usage',
  'quota',
])

export function isProviderSettingsPage(page: string): page is `provider-${ProviderKind}` {
  if (!page.startsWith('provider-')) return false
  const kind = page.slice('provider-'.length)
  return (PROVIDER_KINDS as readonly string[]).includes(kind)
}

export function providerKindFromSettingsPage(page: SettingsPageId): ProviderKind | null {
  return isProviderSettingsPage(page) ? (page.slice('provider-'.length) as ProviderKind) : null
}

export function providerSettingsPage(provider: ProviderKind): `provider-${ProviderKind}` {
  return `provider-${provider}`
}

export function isSettingsPageId(value: string): value is SettingsPageId {
  return STATIC_SETTINGS_PAGES.has(value) || isProviderSettingsPage(value)
}

export type AppRoute =
  | { kind: 'chat'; sessionId: string | null }
  | { kind: 'settings'; page: SettingsPageId; sessionId: string | null }

export function parseAppRoute(pathname: string, search: string): AppRoute {
  const params = new URLSearchParams(search)
  const rawSession = params.get('session')?.trim() || null
  const cleanPath = pathname.replace(/\/+$/, '') || '/'
  if (cleanPath === '/settings') {
    return { kind: 'settings', page: 'general', sessionId: rawSession }
  }
  if (cleanPath.startsWith('/settings/')) {
    const segment = cleanPath.slice('/settings/'.length)
    return {
      kind: 'settings',
      page: isSettingsPageId(segment) ? segment : 'general',
      sessionId: rawSession,
    }
  }
  return { kind: 'chat', sessionId: rawSession }
}

export function formatAppRoute(route: AppRoute): string {
  const query = route.sessionId ? `?session=${encodeURIComponent(route.sessionId)}` : ''
  if (route.kind === 'settings') {
    return `/settings/${route.page}${query}`
  }
  return `/${query}`
}

interface RouterSnapshot {
  route: AppRoute
  href: string
  historyIndex: number
  historyLength: number
}

const listeners = new Set<() => void>()
let historyStack: string[] = []
let historyIndex = 0
let currentSnapshot: RouterSnapshot = initSnapshot()

function readCurrentHref(): string {
  if (typeof window === 'undefined') return '/'
  return `${window.location.pathname}${window.location.search}`
}

function initSnapshot(): RouterSnapshot {
  const href = readCurrentHref()
  historyStack = [href]
  historyIndex = 0
  if (typeof window !== 'undefined') {
    const existing = window.history.state as { launcherNavIndex?: unknown } | null
    if (typeof existing?.launcherNavIndex !== 'number') {
      window.history.replaceState({ ...existing, launcherNavIndex: 0 }, '', href)
    }
  }
  return {
    route: parseAppRoute(
      typeof window === 'undefined' ? '/' : window.location.pathname,
      typeof window === 'undefined' ? '' : window.location.search,
    ),
    href,
    historyIndex: 0,
    historyLength: 1,
  }
}

function emit() {
  for (const listener of listeners) listener()
}

function syncFromLocation(event?: PopStateEvent) {
  if (typeof window === 'undefined') return
  const href = readCurrentHref()
  const stateIdx = (event?.state as { launcherNavIndex?: unknown } | null)?.launcherNavIndex
  if (typeof stateIdx === 'number' && stateIdx >= 0 && stateIdx < historyStack.length) {
    historyIndex = stateIdx
    historyStack[historyIndex] = href
  } else {
    const nextIdx = historyStack.findIndex((entry, idx) => idx !== historyIndex && entry === href)
    if (nextIdx !== -1) {
      historyIndex = nextIdx
    } else {
      historyStack = [...historyStack.slice(0, historyIndex + 1), href]
      historyIndex = historyStack.length - 1
    }
  }
  currentSnapshot = {
    route: parseAppRoute(window.location.pathname, window.location.search),
    href,
    historyIndex,
    historyLength: historyStack.length,
  }
  emit()
}

if (typeof window !== 'undefined') {
  window.addEventListener('popstate', syncFromLocation)
}

export function navigateTo(route: AppRoute, options: { replace?: boolean } = {}) {
  if (typeof window === 'undefined') return
  const nextHref = formatAppRoute(route)
  if (nextHref === currentSnapshot.href && !options.replace) return
  if (options.replace) {
    historyStack[historyIndex] = nextHref
    window.history.replaceState({ launcherNavIndex: historyIndex }, '', nextHref)
  } else {
    historyStack = [...historyStack.slice(0, historyIndex + 1), nextHref]
    historyIndex = historyStack.length - 1
    window.history.pushState({ launcherNavIndex: historyIndex }, '', nextHref)
  }
  currentSnapshot = {
    route: parseAppRoute(window.location.pathname, window.location.search),
    href: nextHref,
    historyIndex,
    historyLength: historyStack.length,
  }
  emit()
}

export function navigateBack() {
  if (typeof window === 'undefined') return
  if (currentSnapshot.route.kind === 'settings') {
    navigateTo({ kind: 'chat', sessionId: currentSnapshot.route.sessionId })
    return
  }
  if (historyIndex <= 0) return
  window.history.back()
}

export function navigateForward() {
  if (typeof window === 'undefined') return
  if (currentSnapshot.route.kind === 'settings') return
  if (historyIndex >= historyStack.length - 1) return
  window.history.forward()
}

export function stripSessionFromHistory(sessionId: string) {
  const encoded = `session=${encodeURIComponent(sessionId)}`
  historyStack = historyStack.map((href) => {
    if (!href.includes(encoded)) return href
    const [path, search = ''] = href.split('?')
    const params = new URLSearchParams(search)
    params.delete('session')
    const rest = params.toString()
    return rest ? `${path}?${rest}` : path
  })
}

function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function getSnapshot(): RouterSnapshot {
  return currentSnapshot
}

export function useAppRouter() {
  const snapshot = useSyncExternalStore(subscribe, getSnapshot, getSnapshot)
  const isSettings = snapshot.route.kind === 'settings'
  return {
    route: snapshot.route,
    href: snapshot.href,
    canGoBack: isSettings || snapshot.historyIndex > 0,
    canGoForward: !isSettings && snapshot.historyIndex < snapshot.historyLength - 1,
    navigate: navigateTo,
    goBack: navigateBack,
    goForward: navigateForward,
  }
}
