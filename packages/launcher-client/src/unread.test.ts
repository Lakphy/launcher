import { expect, test } from 'bun:test'
import type { LauncherClient } from './client'
import type { AgentSession, Command, DaemonSettings } from './generated'
import { acknowledgeRead, providerSettingsChanged, unreadSessions, visibleUnread } from './unread'

const settings: DaemonSettings = {
  disabled_providers: [], provider_binary_overrides: {},
  computer_use_enabled: false, computer_use_allowed_apps: [],
  workspace_unread: ['task', 'other'], workspace_unread_turns: { task: 'turn' },
}

test('a hidden placeholder or a delayed turn cannot acknowledge a newer host reply', () => {
  const full = { id: 'task', turns: [{ id: 'turn', status: 'completed' }] } as AgentSession
  expect(visibleUnread(settings, full)).toBe(true)
  expect(visibleUnread(settings, { ...full, detail_loaded: false })).toBe(false)
  expect(visibleUnread(settings, { ...full, turns: [] })).toBe(false)
  expect(visibleUnread({ ...settings, workspace_unread_turns: { task: 'new' } }, full)).toBe(false)
})

test('a read receipt preserves the other tasks and never changes the provider identity', async () => {
  const calls: Command[] = []
  const client = { generation: 1, connected: true, daemonInfo: { capabilities: ['conditionalSettings'] },
    request: async (command: Extract<Command, { type: 'patchSettings' }>) => {
      calls.push(command)
      return { type: 'settings', settings: command.settings }
    } }
  const before = client as unknown as LauncherClient
  const saved = await acknowledgeRead(before, settings, 'task')
  expect([...unreadSessions(saved)]).toEqual(['other'])
  expect(calls[0]).toMatchObject({ type: 'patchSettings', base: settings })
  expect(providerSettingsChanged(settings, saved)).toBe(false)
  expect(providerSettingsChanged(settings, { ...settings, disabled_providers: ['codex'] })).toBe(true)
  const stale = acknowledgeRead(before, settings, 'other')
  client.generation++
  expect(await stale).toBeUndefined()
  expect([...unreadSessions(settings)]).toEqual(['task', 'other'])
})
