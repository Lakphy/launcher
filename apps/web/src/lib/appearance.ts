import { useSyncExternalStore } from 'react'

export type ThemeChoice = 'system' | 'light' | 'dark'
export type SidebarGrouping = 'project' | 'updated'
export type SidebarOrdering = 'newest' | 'oldest'

export const FONT_SIZE_OPTIONS = [11, 12, 13, 14, 15, 16, 18, 20] as const
export const DEFAULT_UI_FONT_SIZE = 14
export const DEFAULT_CODE_FONT_SIZE = 13

const THEME_KEY = 'launcher.theme'
const UI_FONT_KEY = 'launcher.ui-font-size'
const CODE_FONT_KEY = 'launcher.code-font-size'
const RENDER_MATH_KEY = 'launcher.render-math'
const SIDEBAR_GROUPING_KEY = 'launcher.sidebar-grouping'
const SIDEBAR_ORDERING_KEY = 'launcher.sidebar-ordering'

export interface AppearanceSnapshot {
  theme: ThemeChoice
  resolved: 'light' | 'dark'
  uiFontSize: number
  codeFontSize: number
  renderMath: boolean
  sidebarGrouping: SidebarGrouping
  sidebarOrdering: SidebarOrdering
}

export function readThemeChoice(storage: Pick<Storage, 'getItem'> | null): ThemeChoice {
  const stored = storage?.getItem(THEME_KEY)
  return stored === 'light' || stored === 'dark' ? stored : 'system'
}

export function resolvedTheme(
  choice: ThemeChoice,
  systemPrefersDark: boolean,
): 'light' | 'dark' {
  if (choice === 'system') return systemPrefersDark ? 'dark' : 'light'
  return choice
}

export function applyThemeChoice(
  root: Pick<HTMLElement, 'classList'>,
  choice: ThemeChoice,
  systemPrefersDark: boolean,
) {
  const resolved = resolvedTheme(choice, systemPrefersDark)
  root.classList.toggle('dark', resolved === 'dark')
  root.classList.toggle('light', resolved === 'light')
}

function clampFontSize(raw: string | null, fallback: number): number {
  const n = Number(raw)
  if (!Number.isFinite(n)) return fallback
  const rounded = Math.round(n)
  return rounded >= 9 && rounded <= 24 ? rounded : fallback
}

function systemPrefersDark(): boolean {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return true
  return window.matchMedia('(prefers-color-scheme: dark)').matches
}

function readSnapshot(): AppearanceSnapshot {
  const storage = typeof window === 'undefined' ? null : window.localStorage
  const theme = readThemeChoice(storage)
  const dark = systemPrefersDark()
  const uiFontSize = clampFontSize(storage?.getItem(UI_FONT_KEY) ?? null, DEFAULT_UI_FONT_SIZE)
  const codeFontSize = clampFontSize(
    storage?.getItem(CODE_FONT_KEY) ?? null,
    DEFAULT_CODE_FONT_SIZE,
  )
  const renderMath = storage?.getItem(RENDER_MATH_KEY) !== 'false'
  const rawGrouping = storage?.getItem(SIDEBAR_GROUPING_KEY)
  const sidebarGrouping: SidebarGrouping = rawGrouping === 'project' ? 'project' : 'updated'
  const rawOrdering = storage?.getItem(SIDEBAR_ORDERING_KEY)
  const sidebarOrdering: SidebarOrdering = rawOrdering === 'oldest' ? 'oldest' : 'newest'
  return {
    theme,
    resolved: resolvedTheme(theme, dark),
    uiFontSize,
    codeFontSize,
    renderMath,
    sidebarGrouping,
    sidebarOrdering,
  }
}

function applyToDocument(snapshot: AppearanceSnapshot) {
  if (typeof document === 'undefined') return
  const root = document.documentElement
  root.classList.toggle('dark', snapshot.resolved === 'dark')
  root.classList.toggle('light', snapshot.resolved === 'light')
  root.style.fontSize = `${snapshot.uiFontSize}px`
  root.style.setProperty('--launcher-code-font-size', `${snapshot.codeFontSize}px`)
}

let currentSnapshot: AppearanceSnapshot = readSnapshot()
const listeners = new Set<() => void>()

function emit(next: AppearanceSnapshot) {
  currentSnapshot = next
  applyToDocument(next)
  for (const listener of listeners) listener()
}

if (typeof window !== 'undefined') {
  applyToDocument(currentSnapshot)
  if (typeof window.matchMedia === 'function') {
    const media = window.matchMedia('(prefers-color-scheme: dark)')
    media.addEventListener('change', () => {
      if (currentSnapshot.theme === 'system') {
        emit(readSnapshot())
      }
    })
  }
  window.addEventListener('storage', (event) => {
    if (
      event.key === THEME_KEY ||
      event.key === UI_FONT_KEY ||
      event.key === CODE_FONT_KEY ||
      event.key === RENDER_MATH_KEY ||
      event.key === SIDEBAR_GROUPING_KEY ||
      event.key === SIDEBAR_ORDERING_KEY
    ) {
      emit(readSnapshot())
    }
  })
}

export function setThemeChoice(choice: ThemeChoice) {
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(THEME_KEY, choice)
  }
  emit({ ...currentSnapshot, theme: choice, resolved: resolvedTheme(choice, systemPrefersDark()) })
}

export function setUiFontSize(size: number) {
  const clamped = Math.max(9, Math.min(24, Math.round(size)))
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(UI_FONT_KEY, String(clamped))
  }
  emit({ ...currentSnapshot, uiFontSize: clamped })
}

export function setCodeFontSize(size: number) {
  const clamped = Math.max(9, Math.min(24, Math.round(size)))
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(CODE_FONT_KEY, String(clamped))
  }
  emit({ ...currentSnapshot, codeFontSize: clamped })
}

export function setRenderMath(enabled: boolean) {
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(RENDER_MATH_KEY, enabled ? 'true' : 'false')
  }
  emit({ ...currentSnapshot, renderMath: enabled })
}

export function setSidebarGrouping(grouping: SidebarGrouping) {
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(SIDEBAR_GROUPING_KEY, grouping)
  }
  emit({ ...currentSnapshot, sidebarGrouping: grouping })
}

export function setSidebarOrdering(ordering: SidebarOrdering) {
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(SIDEBAR_ORDERING_KEY, ordering)
  }
  emit({ ...currentSnapshot, sidebarOrdering: ordering })
}

function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function getSnapshot() {
  return currentSnapshot
}

export function useAppearance() {
  const snapshot = useSyncExternalStore(subscribe, getSnapshot, getSnapshot)
  return {
    ...snapshot,
    setTheme: setThemeChoice,
    setUiFontSize,
    setCodeFontSize,
    setRenderMath,
    setSidebarGrouping,
    setSidebarOrdering,
  }
}
