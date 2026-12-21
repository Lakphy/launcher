import type { ActivityItem } from '@launcher/client'
import { QueryClient, QueryClientProvider, defaultScheduler, notifyManager } from '@tanstack/react-query'
import { act, createContext, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import { createSession } from '@/lib/daemon-api'
import { Transcript } from './transcript'

const daemon = vi.hoisted(() => ({
  client: { daemonInfo: { epoch: 'one' }, request: vi.fn() },
  config: { address: 'host' }, phase: 'connected', connectionCount: 1,
}))
vi.mock('@/lib/daemon-context', () => ({ useDaemon: () => daemon }))
vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  keyframes: () => '',
  props: () => ({}),
}))
vi.mock('react-virtuoso', () => ({
  Virtuoso: ({ data, itemContent }: {
    data: unknown[]
    itemContent: (index: number, item: unknown) => ReactNode
  }) => itemContent(0, data[0]),
}))
vi.mock('./markdown-view', () => ({ TranscriptLinkContext: createContext(null) }))
vi.mock('./image-preview', () => ({ ImagePreview: () => null }))
vi.mock('./primitives/menu', () => ({ ContextMenuSurface: () => null }))

function panel() {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  notifyManager.setScheduler(queueMicrotask)
  const queryClient = new QueryClient()
  const host = document.createElement('div')
  const root = createRoot(host)
  const request = daemon.client.request
  onTestFinished(() => {
    act(() => root.unmount())
    queryClient.clear()
    notifyManager.setScheduler(defaultScheduler)
    vi.unstubAllGlobals()
    request.mockReset()
    daemon.connectionCount = 1
  })
  const command: ActivityItem = Object.freeze({
    id: 'command', kind: 'command', source_id: null, title: 'echo',
    detail: null, complete: true, failed: false, reasoning: null,
    output: 'summary…', output_ref: 'blob',
  })
  const show = (id = 'session') => {
    const session = createSession('project', 'codex', false)
    session.id = id
    session.transcript_blocks.push({
      after_message: 0, turn_id: null, content: { kind: 'activities', data: [command] },
    })
    return act(async () => root.render(
      <QueryClientProvider client={queryClient}>
        <Transcript
          session={session} cwd="/repo" backgroundWork={[]} findOpen={false}
          onCloseFind={vi.fn()} onOpenLink={vi.fn()} onOpenFile={vi.fn()} onOpenBackgroundWork={vi.fn()}
          onCopyToComposer={vi.fn()} onForkFromResponse={vi.fn()}
        />
      </QueryClientProvider>,
    ))
  }
  const expand = () => act(async () => host.querySelector<HTMLButtonElement>('button[aria-expanded]')!.click())
  const click = (label: string) => act(async () =>
    Array.from(host.querySelectorAll('button')).find((b) => b.textContent === label)!.click(),
  )
  return { command, host, request, show, expand, click }
}

test('only the expanded command reads its output, with paging and no session mutation', async () => {
  const { command, host, show, request, expand, click } = panel()
  request.mockResolvedValue({ type: 'toolOutput', output: 'a'.repeat(10_000) + 'last line' })
  await show()
  expect(request).not.toHaveBeenCalled()
  await act(async () => host.querySelector('button')!.click())
  expect(request).not.toHaveBeenCalled()
  await expand()
  expect(request).toHaveBeenCalledWith({ type: 'readToolOutput', sessionId: 'session', outputId: 'blob' }, 'session')
  expect(host.querySelector('pre')?.textContent).toHaveLength(10_000)
  await click('Next page')
  expect(host.querySelector('pre')?.textContent).toBe('last line')
  expect(request).toHaveBeenCalledTimes(1)
  expect(command.output).toBe('summary…')
  await expand()
  expect(host.querySelector('pre')).toBeNull()
})

test('a late response cannot replace another session or connection preview', async () => {
  const { host, request, show, expand, click } = panel()
  const delayed = Promise.withResolvers<unknown>()
  request.mockReturnValueOnce(delayed.promise)
    .mockRejectedValueOnce(new Error('unavailable'))
    .mockResolvedValueOnce({ type: 'toolOutput', output: 'other task' })
    .mockResolvedValueOnce({ type: 'toolOutput', output: null })
  await show()
  await act(async () => host.querySelector('button')!.click())
  await expand()
  expect(host.querySelector('pre')?.textContent).toBe('summary…')
  const copy = () => host.querySelector<HTMLButtonElement>('button[aria-label="Copy"]')!
  expect(copy().disabled).toBe(true)
  await show('other')
  expect(host.querySelector('pre')?.textContent).toBe('summary…')
  expect(copy().disabled).toBe(true)
  await click('Retry')
  expect(host.querySelector('pre')?.textContent).toBe('other task')
  expect(copy().disabled).toBe(false)
  daemon.connectionCount++
  await show('other')
  await act(async () => delayed.resolve({ type: 'toolOutput', output: 'stale' }))
  expect(host.querySelector('pre')?.textContent).toBe('summary…')
  expect(copy().disabled).toBe(true)
  expect(host.textContent).toContain('Retry')
  expect(request).toHaveBeenCalledTimes(4)
})
