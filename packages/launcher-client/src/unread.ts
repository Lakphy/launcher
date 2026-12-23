import type { LauncherClient } from './client'
import type { AgentSession, DaemonSettings } from './generated'

export function unreadSessions(settings?: DaemonSettings | null): Set<string> {
  const rows = settings?.workspace_unread
  return new Set(Array.isArray(rows) ? rows.filter((id): id is string => typeof id === 'string') : [])
}

/** Only acknowledge a reply once its completed turn is actually loaded.
 * A settings change may arrive ahead of the transcript or a reconnect. */
export function visibleUnread(settings?: DaemonSettings | null, session?: AgentSession | null) {
  if (!session || session.detail_loaded === false || !Array.isArray(settings?.workspace_unread)
    || !settings.workspace_unread.includes(session.id)) return false
  const turns = settings.workspace_unread_turns
  const expected = turns && typeof turns === 'object' && !Array.isArray(turns) ? turns[session.id] : null
  return !expected || session.turns.some(turn => turn.id === expected && turn.status === 'completed')
}

export async function acknowledgeRead(client: LauncherClient, base: DaemonSettings, id: string) {
  if (!client.connected || !client.daemonInfo?.capabilities.includes('conditionalSettings')) return
  const generation = client.generation
  const remaining = unreadSessions(base)
  if (!remaining.delete(id)) return
  const response = await client.request({ type: 'patchSettings', base,
    settings: { ...base, workspace_unread: [...remaining] } })
  if (client.connected && generation === client.generation && response.type === 'settings') return response.settings
}

/** Unread and pinned task changes share the settings channel. Refreshing
 * those flags should never launch a provider probe or a quota request. */
export function providerSettingsChanged(before?: DaemonSettings, after?: DaemonSettings) {
  if (!before || !after) return true
  return JSON.stringify(before.disabled_providers) !== JSON.stringify(after.disabled_providers)
    || JSON.stringify(before.provider_binary_overrides) !== JSON.stringify(after.provider_binary_overrides)
}
