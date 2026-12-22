import {
  backgroundKeyId,
  reduceBackgroundWork,
  type BackgroundWorkItem,
  type Command,
  type SubagentRecord,
} from '@launcher/client'
import { QueryClient, QueryClientProvider, defaultScheduler, notifyManager } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import { liveBackgroundCount } from '@/lib/right-panel-state'
import { RightPanel, type RightPanelTab } from './right-panel'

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
  const history = vi.fn()
  const openItem = vi.fn()
  const stop = vi.fn()
  const update = vi.fn()
  const select = vi.fn()
  const commit = vi.fn()
  const compare = vi.fn()
  const render = (
    tab: RightPanelTab | RightPanelTab[] | null,
    backgroundWork: BackgroundWorkItem[],
    active = true,
    hasSession = true,
    supportsRuns = true,
  ) => act(async () => root.render(
    <QueryClientProvider client={client}>
      <RightPanel
        width={500} cwd="/project" active={active} canReview={!tab} workspaceGit={{ root: '/project', branch: 'main', commit, compare }}
        tabs={Array.isArray(tab) ? tab : tab ? [tab] : []}
        activeTabId={(Array.isArray(tab) ? tab[0] : tab)?.id ?? null}
        backgroundWork={backgroundWork} onStopBackgroundWork={stop}
        onOpenBackgroundWork={hasSession ? openItem : undefined}
        onOpenSubagentHistory={hasSession && supportsRuns ? history : undefined}
        onClosePanel={vi.fn()} onAddTab={vi.fn()} onCloseTab={vi.fn()} onSelectTab={select}
        onPublish={vi.fn()} onUpdateTab={update}
      />
    </QueryClientProvider>,
  ))
  const show = (sessionId: string, active = true) =>
    render({ id: 'history', kind: 'subagentHistory', sessionId }, [], active)
  const button = (label: string) => Array.from(host.querySelectorAll('button')).find((item) =>
    item.textContent?.startsWith(label) || item.getAttribute('aria-label') === label,
  )
  const click = (label: string) => act(async () => button(label)!.click())
  return { show, host, button, render, history, openItem, stop, update, select, commit, compare, click }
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
  expect(host.textContent?.match(/Subagent runs/g)).toHaveLength(1)
  expect(host.querySelectorAll('[aria-label="Refresh"]')).toHaveLength(1)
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
  await click('Back to runs')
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
  expect(host.textContent).toContain('No subagent runs')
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

test('overview exposes workspace Git actions and history remains accessible without live work', async () => {
  const { render, host, history, click, button, commit, compare } = historyPanel()
  await render(null, [])
  expect(host.querySelector('[role="group"]')?.getAttribute('aria-label')).toBe('project · main')
  expect(Array.from(host.querySelectorAll('h3'), (heading) => heading.textContent))
    .toEqual(['Subagents (0)', 'Background processes (0)'])
  const more = button('Subagent runs')!
  expect(more.title).toBe('Subagent runs')
  expect(more.textContent).toBe('More')
  expect(more.parentElement?.querySelector('h3')?.textContent).toBe('Subagents (0)')
  expect(host.textContent).not.toContain('Subagent runs')
  expect(host.textContent).not.toContain('No background work')
  expect(host.querySelector('details')).toBeNull()
  await click('Commit or push')
  await click('Compare branch')
  expect(commit).toHaveBeenCalledOnce()
  expect(compare).toHaveBeenCalledOnce()
  await click('Subagent runs')
  await render({ id: 'bg', kind: 'background', itemKey: '' }, [])
  expect(host.textContent).toContain('Subagents (0)')
  await click('Subagent runs')
  expect(history).toHaveBeenCalledTimes(2)
})

test('overview omits session controls in a workspace with no current session', async () => {
  const { host, render, button } = historyPanel()
  await render(null, [], true, false)
  expect(button('Subagent runs')).toBeUndefined()
  expect(host.querySelectorAll('h3')).toHaveLength(0)
  expect(button('Commit or push')).toBeDefined()
})

test('overview keeps only live children beside More and folds finished processes separately', async () => {
  const { host, render, click, button, openItem, update, stop } = historyPanel()
  const finished = record(1).item
  const agent: BackgroundWorkItem = {
    ...finished, status: 'running', title: 'Reviewer', key: { kind: 'subagent', providerId: 'same' },
  }
  const process: BackgroundWorkItem = {
    ...agent, title: 'Runner', key: { kind: 'process', providerId: 'same' },
  }
  const completedProcess: BackgroundWorkItem = {
    ...finished, title: 'Build', key: { kind: 'process', providerId: 'build' },
  }
  await render(null, [process, finished, agent, completedProcess])
  expect(host.textContent).toMatch(/Subagents \(1\).*More.*Reviewer.*Background processes \(1\).*Runner.*Finished \(1\)/)
  expect(button('Review 1')).toBeUndefined()
  expect(button('Background')).toBeUndefined()
  expect(host.querySelector('details')?.open).toBe(false)
  await click('Stop Reviewer')
  expect(stop).toHaveBeenCalledWith(agent)
  expect(openItem).not.toHaveBeenCalled()
  await click('Runner')
  await click('Reviewer')
  await act(async () => host.querySelector('summary')!.click())
  await click('Build')
  expect(openItem.mock.calls).toEqual([[process], [agent], [completedProcess]])
  expect(update).not.toHaveBeenCalled()
})

test('background tab opens live details and filters unmanageable foreground processes', async () => {
  const { render, host, button, click, stop, update } = historyPanel()
  const finished = record(1).item
  const agent: BackgroundWorkItem = {
    ...finished, title: 'Live review', key: { kind: 'subagent', providerId: 'a' }, status: 'running',
  }
  const process: BackgroundWorkItem = {
    ...agent, title: 'Server', key: { kind: 'process', providerId: 'p' }, background: false,
  }
  const foreground: BackgroundWorkItem = {
    ...process, title: 'Quick command', key: { kind: 'process', providerId: 'q' }, canStop: false,
  }
  const items = [foreground, finished, process, agent]
  const showList = (itemKey: string) => render({ id: 'bg', kind: 'background', itemKey }, items)
  await showList('')
  expect(liveBackgroundCount(items)).toBe(2)
  expect(host.textContent).toContain('Background processes (1)')
  expect(host.textContent).toContain('Subagents (1)')
  expect(host.textContent).not.toContain('Quick command')
  expect(host.querySelector('details')).toBeNull()
  expect(button('Review 1')).toBeUndefined()
  expect(button('Stop Review 1')).toBeUndefined()
  await click('Stop Server')
  expect(stop).toHaveBeenCalledWith(process)
  await click('Live review')
  expect(update).toHaveBeenCalledWith('bg', { itemKey: 'subagent:a' })
  await showList('subagent:a')
  await click('Background')
  expect(update).toHaveBeenCalledWith('bg', { itemKey: '' })
  await showList('process:q')
  expect(host.textContent).toContain('Quick command')
  expect(button('Stop')).toBeUndefined()
})

test('opening a background detail or returning to its list selects the existing tab', async () => {
  const { render, click, select, update } = historyPanel()
  const item: BackgroundWorkItem = { ...record(1).item, status: 'running' }
  const list: RightPanelTab = { id: 'list', kind: 'background', itemKey: '' }
  const detail: RightPanelTab = { id: 'detail', kind: 'background', itemKey: backgroundKeyId(item.key) }
  await render([list, detail], [item])
  await click('Review 1')
  await render([detail, list], [item])
  await click('Background')
  expect(select.mock.calls).toEqual([['detail'], ['list']])
  expect(update).not.toHaveBeenCalled()
})

test('a foreground process stays in its group while stopping and cannot be stopped twice', async () => {
  const { render, host, button, click, stop, openItem, history, update } = historyPanel()
  const process: BackgroundWorkItem = {
    ...record(1).item, key: { kind: 'process', providerId: 'p' },
    title: 'Server', status: 'running', background: false, controlId: 'server', output: 'Serving',
  }
  await render(null, [process])
  await click('Stop Server')
  expect(stop).toHaveBeenCalledWith(process)
  const items = reduceBackgroundWork([process], { type: 'stopRequested', key: process.key, controlId: 'server' })
  await render(null, items)
  expect(liveBackgroundCount(items)).toBe(1)
  const row = button('Server')
  expect(row?.closest('section')?.querySelector('h3')?.textContent).toBe('Background processes (1)')
  expect(row?.textContent).toContain('Stopping')
  expect(button('Stop Server')).toBeUndefined()
  await click('Server')
  expect(openItem).toHaveBeenCalledWith(items[0])
  const itemKey = backgroundKeyId(openItem.mock.calls[0]![0].key)
  await render({ id: 'bg', kind: 'background', itemKey }, items)
  expect(host.querySelector('pre')?.textContent).toBe('Serving')
  expect(button('Stop')).toBeUndefined()
  expect(stop).toHaveBeenCalledOnce()
  await click('Subagent runs')
  expect(history).toHaveBeenCalledOnce()
  await click('Background')
  expect(update).toHaveBeenCalledWith('bg', { itemKey: '' })
})

test('older daemons retain completed children when runs cannot be opened', async () => {
  const { render, host, button, click, openItem } = historyPanel()
  const finished = record(5).item
  await render(null, [finished])
  expect(button('More')).toBeDefined()
  expect(host.querySelector('details')).toBeNull()
  await render(null, [finished], true, true, false)
  expect(button('More')).toBeUndefined()
  expect(host.querySelector('summary')?.textContent).toContain('Finished (1)')
  await act(async () => host.querySelector('summary')!.click())
  await click('Review 5')
  expect(openItem).toHaveBeenCalledWith(finished)
})

test('the runs list refreshes on start and finish and uses only server rows, even for reused provider IDs', async () => {
  const { render, host, click, button } = historyPanel()
  const tab: RightPanelTab = { id: 'history', kind: 'subagentHistory', sessionId: 's' }
  const past = record(11)
  const current = record(12)
  current.item.status = 'running'
  let entries = [past]
  const commands: Command[] = []
  daemon.client.request.mockImplementation(async (command: Command) => {
    commands.push(command)
    if (command.type === 'listSubagents') return { type: 'subagentHistory', entries, nextBefore: null }
    if (command.type === 'readSubagentOutput') {
      return { type: 'subagentOutput', text: 'run ' + command.id, nextOffset: null, totalBytes: 6 }
    }
    throw new Error('Unexpected command')
  })
  await render(tab, [])
  expect(button('Review 11')).toBeDefined()
  entries = [current, past]
  const local = { ...current.item, title: 'Local copy' }
  await render(tab, [local])
  expect(button('Review 12')?.textContent).toContain('Running')
  expect(host.textContent).not.toContain('Local copy')
  expect(host.textContent?.match(/Review 11/g)).toHaveLength(1)
  await render(tab, [{ ...local, output: 'stream', updatedAtMs: 5000 }])
  expect(commands).toHaveLength(2)
  await click('Review 12')
  expect(host.querySelector('pre')?.textContent).toBe('run 12')
  expect(button('Stop')).toBeUndefined()
  await click('Back to runs')
  const beforeFinish = commands.length
  entries = [record(12), past]
  await render(tab, [entries[0]!.item])
  expect(commands).toHaveLength(beforeFinish + 1)
  expect(button('Review 12')?.textContent).toContain('Completed')
  await click('Refresh')
  expect(commands).toHaveLength(beforeFinish + 2)
  for (const id of [12, 11]) {
    await click('Review ' + id)
    expect(host.querySelector('pre')?.textContent).toBe('run ' + id)
    await click('Back to runs')
  }
})

test('run metadata follows lifecycle changes by record ID without resetting the selected output page', async () => {
  const { render, host, click } = historyPanel()
  const tab: RightPanelTab = { id: 'history', kind: 'subagentHistory', sessionId: 's' }
  const current = record(8)
  current.item.status = 'running'
  const commands: Command[] = []
  daemon.client.request.mockImplementation(async (command: Command) => {
    commands.push(command)
    if (command.type === 'listSubagents') {
      if (command.before === null) return { type: 'subagentHistory', entries: [record(14)], nextBefore: 14 }
      if (command.before === 14) return { type: 'subagentHistory', entries: [current], nextBefore: null }
      if (command.before === 9) return { type: 'subagentHistory', entries: [record(8), record(7)], nextBefore: null }
    }
    if (command.type === 'readSubagentOutput' && command.id === 8) {
      return command.offset === 0
        ? { type: 'subagentOutput', text: '前', nextOffset: 3, totalBytes: 6 }
        : { type: 'subagentOutput', text: '后', nextOffset: null, totalBytes: 6 }
    }
    throw new Error('Unexpected command')
  })
  await render(tab, [current.item])
  await click('Earlier')
  await click('Review 8')
  await click('Next page')
  expect(host.textContent).toContain('Running')
  const output = host.querySelector('pre')!
  expect(output.textContent).toBe('后')
  commands.length = 0
  await render(tab, [record(8).item])
  expect(commands).toEqual([{ type: 'listSubagents', sessionId: 's', before: 9 }])
  expect(host.textContent).toContain('#8 · Completed')
  expect(host.querySelector('pre')).toBe(output)
  await click('Refresh')
  expect(commands).toContainEqual({ type: 'readSubagentOutput', sessionId: 's', id: 8, offset: 3 })
  await click('Previous page')
  expect(host.textContent).toContain('#8 · Completed')
  expect(host.querySelector('pre')?.textContent).toBe('前')
  await click('Back to runs')
  expect(commands.at(-1)).toEqual({ type: 'listSubagents', sessionId: 's', before: 14 })
})

test('refresh and retry preserve available output and never substitute another run with the same provider ID', async () => {
  const { show, host, click } = historyPanel()
  const current = record(12)
  current.item.status = 'running'
  let entries = [record(11)]
  let fail = false
  daemon.client.request.mockImplementation(async (command: Command) => {
    if (fail) throw new Error('Offline')
    if (command.type === 'listSubagents') {
      return { type: 'subagentHistory', entries: command.before === null ? [current] : entries, nextBefore: null }
    }
    if (command.type === 'readSubagentOutput') {
      return { type: 'subagentOutput', text: 'Output 12', nextOffset: null, totalBytes: 9 }
    }
    throw new Error('Unexpected command')
  })
  await show('s')
  await click('Review 12')
  await click('Refresh')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('no longer available')
  expect(host.textContent).toContain('#12 · Running')
  expect(host.textContent).not.toContain('Review 11')
  entries = [record(12), record(11)]
  await click('Retry')
  expect(host.querySelector('[role="alert"]')).toBeNull()
  expect(host.textContent).toContain('#12 · Completed')
  fail = true
  await click('Refresh')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('Offline')
  expect(host.textContent).toContain('#12 · Completed')
  expect(host.querySelector('pre')?.textContent).toBe('Output 12')
})

test('a failed background refresh keeps the detail and a late retry cannot replace another session’s run', async () => {
  const { show, render, host, click } = historyPanel()
  const pending = Promise.withResolvers<unknown>()
  const current = record(8)
  current.item.status = 'running'
  const other = record(8)
  other.item.title = 'Other run'
  const firstList = { type: 'subagentHistory', entries: [current], nextBefore: null }
  const firstOutput = { type: 'subagentOutput', text: 'First', nextOffset: null, totalBytes: 5 }
  daemon.client.request
    .mockResolvedValueOnce(firstList)
    .mockResolvedValueOnce(firstOutput)
    .mockRejectedValueOnce(new Error('Offline'))
    .mockResolvedValueOnce(firstOutput)
    .mockReturnValueOnce(pending.promise)
    .mockResolvedValueOnce({ ...firstList, entries: [other] })
    .mockResolvedValueOnce({ ...firstOutput, text: 'Second', totalBytes: 6 })
  await show('s')
  await click('Review 8')
  // The first local event may be the completion of an already-running child.
  await render({ id: 'history', kind: 'subagentHistory', sessionId: 's' }, [record(8).item])
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('Offline')
  expect(host.textContent).toContain('#8 · Running')
  expect(host.querySelector('pre')?.textContent).toBe('First')
  await click('Retry')
  await show('other')
  await click('Other run')
  await act(async () => pending.resolve(firstList))
  expect(host.textContent).toContain('Other run')
  expect(host.textContent).toContain('#8 · Completed')
  expect(host.querySelector('pre')?.textContent).toBe('Second')
  expect(host.querySelector('[role="alert"]')).toBeNull()
})
