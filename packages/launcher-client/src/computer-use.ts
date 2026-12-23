import type { LauncherClient } from './client'
import type { ProviderKind } from './generated'
import { supportsComputerUse } from './usage'

// No grant or preview survives a socket replacement. A device may observe an
// existing host task without making any new prompt privileged.
type Grant = {
  generation: number
  tasks: Set<string>
  previews: Map<string, { opened: Promise<unknown>; viewers: number }>
}
const grants = new WeakMap<LauncherClient, Grant>()
const revocations = new WeakMap<LauncherClient, number>()
const listeners = new WeakMap<LauncherClient, Set<() => void>>()

export function observeComputerAccess(client: LauncherClient, update: () => void) {
  const observers = listeners.get(client) ?? new Set<() => void>()
  listeners.set(client, observers)
  observers.add(update)
  return () => { observers.delete(update) }
}

function changed(client: LauncherClient) {
  for (const update of listeners.get(client) ?? []) update()
}

export function revokeComputerAccess(client: LauncherClient) {
  grants.delete(client)
  revocations.set(client, (revocations.get(client) ?? 0) + 1)
  changed(client)
}

export function computerAuthorized(client: LauncherClient): boolean {
  const grant = grants.get(client)
  return Boolean(client.connected && grant && grant.generation === client.generation)
}

export async function authorizeComputer(client: LauncherClient, code: string) {
  const generation = client.generation
  const before = revocations.get(client)
  const result = await client.request({ type: 'authorizeComputerUse', credential: code.trim() })
  if (result.type !== 'ack' || generation !== client.generation || !client.connected || before !== revocations.get(client)) {
    throw new Error('Computer Use authorization expired')
  }
  if (!computerAuthorized(client)) grants.set(client, { generation, tasks: new Set(), previews: new Map() })
  changed(client)
}

export function computerTaskSelected(client: LauncherClient, task: string) {
  return computerAuthorized(client) && Boolean(grants.get(client)?.tasks.has(task))
}

export function selectComputerTask(client: LauncherClient, task: string, selected = true) {
  const grant = grants.get(client)
  if (!task || !grant || client.generation !== grant.generation) return
  if (selected) grant.tasks.add(task)
  else grant.tasks.delete(task)
  changed(client)
}

/** Only the composer that created this exact task can transfer its opt-in. */
export function bindComputerDraft(client: LauncherClient, draft: string, task: string) {
  const grant = grants.get(client)
  if (grant && computerAuthorized(client) && grant.tasks.delete(draft)) {
    grant.tasks.add(task)
    changed(client)
  }
}

export function startComputerTask(client: LauncherClient, provider: ProviderKind, task: string): boolean {
  const grant = grants.get(client)
  if (!grant || !computerAuthorized(client) || !supportsComputerUse(provider)) return false
  if (!grant.tasks.delete(task)) return false
  changed(client)
  return true
}

export function watchComputer(
  client: LauncherClient, sessionId: string, runtimeId: string,
  image: (url?: string) => void, failed: (message: string) => void,
) {
  const generation = client.generation
  const grant = grants.get(client)
  if (!grant || !computerAuthorized(client)) {
    failed('Computer Use authorization expired')
    return () => {}
  }
  const key = sessionId + ':' + runtimeId
  const live = grant.previews.get(key) ?? {
    opened: client.request({ type: 'watchComputerUse', watching: true }, sessionId, runtimeId),
    viewers: 0,
  }
  grant.previews.set(key, live)
  live.viewers++
  let active = true
  const unsubscribe = client.subscribe(sessionId, runtimeId, ({ event, sequence, sessionId: sid, runtimeId: rid }) => {
    if (!active || generation !== client.generation || grants.get(client) !== grant ||
      sid !== sessionId || rid !== runtimeId) return
    if (event.kind === 'turnFinished' || event.kind === 'processExited') image()
    if (sequence !== 0 || event.kind !== 'computerUseUpdated') return
    const frame = event.payload as { imageUrl?: unknown; visible?: unknown } | null
    const url = frame?.imageUrl
    image(frame?.visible && typeof url === 'string' && url.startsWith('data:image/png;base64,') ? url : undefined)
  })
  void live.opened
    .catch(error => { if (active && generation === client.generation) failed(String(error)) })
  return () => {
    if (!active) return
    active = false
    unsubscribe()
    if (--live.viewers > 0) return
    grant.previews.delete(key)
    if (client.connected && generation === client.generation && grants.get(client) === grant) {
      void client.request({ type: 'watchComputerUse', watching: false }, sessionId, runtimeId).catch(() => {})
    }
  }
}
