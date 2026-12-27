import type { AgentSession, Project } from '@launcher/client'
import { isProjectlessProject } from './project-presentation'

export type RememberedNavigation =
  | { kind: 'newTask'; projectId?: string }
  | { kind: 'session'; sessionId: string }

export type RouteDestinationTransition = 'newTask' | 'session' | null

export type TaskRemovalDestination =
  | { kind: 'session'; sessionId: string }
  | { kind: 'newTask'; project: Project }
  | { kind: 'projectless' }
  | { kind: 'none' }

interface NavigationStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
}

const STORAGE_KEY = 'launcher.navigation'

export function routeDestinationTransition(
  previousSessionId: string | undefined,
  sessionId: string | undefined,
  newTaskMode: boolean,
): RouteDestinationTransition {
  if (previousSessionId === sessionId) return null
  if (sessionId) return 'session'
  return previousSessionId && !newTaskMode ? 'newTask' : null
}

/** Match Desktop's destination after removing the selected task. */
export function taskRemovalDestination(
  previousProjects: Project[],
  nextProjects: Project[],
  nextSessions: AgentSession[],
  removed: AgentSession,
): TaskRemovalDestination {
  const nextSession = nextSessions
    .filter((session) => session.project_id === removed.project_id)
    .sort((left, right) => right.updated_at - left.updated_at)[0]
  if (nextSession) return { kind: 'session', sessionId: nextSession.id }

  const removedProject = previousProjects.find((project) => project.id === removed.project_id)
  if (removedProject && isProjectlessProject(removedProject)) {
    return { kind: 'projectless' }
  }

  const project = nextProjects.find((project) => project.id === removed.project_id)
  return project ? { kind: 'newTask', project } : { kind: 'none' }
}

const navigation = new Map<string, string>()

export function browserNavigationStorage(): NavigationStorage | null {
  return typeof window === 'undefined' ? null : {
    getItem: (key) => navigation.get(key) ?? null,
    setItem: (key, value) => { navigation.set(key, value) },
  }
}

export function readRememberedNavigation(
  storage: NavigationStorage | null,
  serverKey: string,
): RememberedNavigation | null {
  if (!storage) return null
  try {
    const entries = JSON.parse(storage.getItem(STORAGE_KEY) ?? '{}') as Record<string, unknown>
    return parseNavigation(entries[serverKey])
  } catch {
    return null
  }
}

export function writeRememberedNavigation(
  storage: NavigationStorage | null,
  serverKey: string,
  navigation: RememberedNavigation,
) {
  if (!storage) return
  let entries: Record<string, unknown> = {}
  try {
    const parsed = JSON.parse(storage.getItem(STORAGE_KEY) ?? '{}')
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) entries = parsed
  } catch {
    // Replace malformed navigation state with the current destination.
  }
  entries[serverKey] = navigation
  try {
    storage.setItem(STORAGE_KEY, JSON.stringify(entries))
  } catch {
    // Navigation still works when browser storage is unavailable.
  }
}

export function clearRememberedNavigation(
  storage: NavigationStorage | null,
  serverKey: string,
) {
  if (!storage) return
  try {
    const parsed = JSON.parse(storage.getItem(STORAGE_KEY) ?? '{}')
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed) && serverKey in parsed) {
      delete (parsed as Record<string, unknown>)[serverKey]
      storage.setItem(STORAGE_KEY, JSON.stringify(parsed))
    }
  } catch {
    // Ignore disposable navigation cleanup errors.
  }
}

function parseNavigation(value: unknown): RememberedNavigation | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  const navigation = value as Record<string, unknown>
  if (navigation.kind === 'newTask') {
    return {
      kind: 'newTask',
      projectId: typeof navigation.projectId === 'string' ? navigation.projectId : undefined,
    }
  }
  if (navigation.kind === 'session' && typeof navigation.sessionId === 'string') {
    return { kind: 'session', sessionId: navigation.sessionId }
  }
  return null
}
