import type { Command, SubagentRecord } from '@launcher/client'
import { QueryClient, QueryClientProvider, defaultScheduler, notifyManager } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import { RightPanel } from './right-panel'

vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  props: () => ({}),
}))
vi.mock('./primitives/menu', () => ({ ActionMenu: () => null }))
vi.mock('./markdown-view', () => ({ MarkdownView: () => null }))
vi.mock('@ui-sdk/react/toast', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
const daemon = vi.hoisted(() => ({
  client: { request: vi.fn(), daemonInfo: { capabilities: ['subagentHistory'] } },
  phase: 'connected',
  connectionCount: 1,
  config: { address: 'host' },
}))
vi.mock('@/lib/daemon-context', () => ({ useDaemon: () => daemon }))

function record(id: number): SubagentRecord {
  return {
    id, runtimeId: 'runtime-' + id, outputBytes: 6,
    item: {
      key: { kind: 'subagent', providerId: 'reused' }, title: 'Review ' + id,
      role: 'Reviewer', model: 'test', status: 'completed', detail: 'Done',
      background: true, canStop: true, controlId: 'stale-id', parentId: 'root',
      originActivityId: 'task', command: 'Check parser', cwd: null, exitCode: null,
      startedAtMs: 2000, updatedAtMs: 3000, durationMs: 1000, output: null,
      outputTruncated: false,
    },
  }
}

function historyPanel() {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  notifyManager.setScheduler(queueMicrotask)
  const client = new QueryClient()
  const host = document.createElement('div')
  const root = createRoot(host)
  onTestFinished(() => {
    act(() => root.unmount())
    client.clear()
    notifyManager.setScheduler(defaultScheduler)
    vi.unstubAllGlobals()
    daemon.client.request.mockReset()
    daemon.phase = 'connected'
  })
  const show = (sessionId: string, active = true) => act(async () => root.render(
    <QueryClientProvider client={client}>
      <RightPanel
        width={500} cwd="/project" active={active} canReview={false}
        tabs={[{ id: 'history', kind: 'subagentHistory', sessionId }]} activeTabId="history"
        backgroundWork={[]} onStopBackgroundWork={vi.fn()} onClosePanel={vi.fn()}
        onAddTab={vi.fn()} onCloseTab={vi.fn()} onSelectTab={vi.fn()} onPublish={vi.fn()} onUpdateTab={vi.fn()}
      />
    </QueryClientProvider>,
  ))
  const button = (label: string) => Array.from(host.querySelectorAll('button')).find((item) =>
    item.textContent?.startsWith(label) || item.getAttribute('aria-label') === label,
  )
  return { show, host, button, click: (label: string) => act(async () => button(label)!.click()) }
}

test('history survives an empty live registry, pages UTF-8 output and never restores controls', async () => {
  const { host, show, click, button } = historyPanel()
  const commands: Command[] = []
  daemon.client.request.mockImplementation(async (command: Command) => {
    commands.push(command)
    if (command.type === 'listSubagents') {
      return { type: 'subagentHistory', entries: [record(command.before ? 8 : 9)], nextBefore: command.before ? null : 9 }
    }
    if (command.type === 'readSubagentOutput' && command.id === 8) {
      const first = command.offset === 0
      return { type: 'subagentOutput', text: first ? '前' : '后', nextOffset: first ? 3 : null, totalBytes: 6 }
    }
    throw new Error('Unexpected command')
  })
  await show('s', false)
  expect(commands).toEqual([])
  await show('s')
  await click('Earlier')
  expect(commands).toEqual([
    { type: 'listSubagents', sessionId: 's', before: null },
    { type: 'listSubagents', sessionId: 's', before: 9 },
  ])
  await click('Review 8')
  expect(host.textContent).toContain('Check parser')
  expect(host.querySelector('pre')?.textContent).toBe('前')
  expect(button('Stop')).toBeUndefined()
  await click('Next page')
  expect(commands.at(-1)).toEqual({ type: 'readSubagentOutput', sessionId: 's', id: 8, offset: 3 })
  expect(host.querySelector('pre')?.textContent).toBe('后')
  await click('Previous page')
  expect(host.querySelector('pre')?.textContent).toBe('前')
  await click('Back to history')
  expect(button('Review 8')).toBeDefined()
  await click('Later')
  expect(button('Review 9')).toBeDefined()
})

test('late history output cannot leak into a different session or a replacement connection', async () => {
  const { host, show, click } = historyPanel()
  const delayed = Promise.withResolvers<unknown>()
  daemon.client.request.mockResolvedValueOnce({ type: 'subagentHistory', entries: [record(8)], nextBefore: null })
    .mockReturnValueOnce(delayed.promise)
    .mockRejectedValueOnce(new Error('Unavailable'))
    .mockResolvedValueOnce({ type: 'subagentHistory', entries: [], nextBefore: null })
    .mockResolvedValueOnce({ type: 'subagentHistory', entries: [record(9)], nextBefore: null })
  await show('s')
  await click('Review 8')
  await show('other')
  expect(host.textContent).toContain('Unavailable')
  await click('Retry')
  expect(host.textContent).toContain('No subagent history')
  daemon.phase = 'disconnected'
  await show('s')
  expect(host.textContent).toContain('connection closed')
  daemon.phase = 'connected'
  daemon.connectionCount++
  await show('s')
  await act(async () => delayed.resolve({ type: 'subagentOutput', text: 'stale', nextOffset: null, totalBytes: 5 }))
  expect(host.textContent).toContain('Review 9')
  expect(host.textContent).not.toContain('stale')
})
