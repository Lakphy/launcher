import { reduceRuntimeEvent, type AgentSession, type LauncherClient, type SequencedEvent } from '@launcher/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, test, vi } from 'vitest'
import { beginTurn, createSession, daemonKeys } from './daemon-api'
import { RuntimeProvider, useRuntime } from './runtime-context'

const client = vi.hoisted(() => ({
  connected: true,
  request: vi.fn(),
  notify: async () => {},
  subscribe: vi.fn<LauncherClient['subscribe']>(() => () => {}),
}))
vi.mock('./daemon-context', () => ({
  useDaemon: () => ({ client, config: { address: 'host' }, phase: 'connected' }),
}))

test('a recovered prompt survives replay and late replies only dismiss their own request', async ({ onTestFinished }) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const root = createRoot(document.createElement('div'))
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  onTestFinished(() => {
    act(() => root.unmount())
    cache.clear()
    vi.unstubAllGlobals()
  })
  let runtime!: ReturnType<typeof useRuntime>
  function Probe() {
    runtime = useRuntime()
    return null
  }
  await act(async () => root.render(
    <QueryClientProvider client={cache}>
      <RuntimeProvider><Probe /></RuntimeProvider>
    </QueryClientProvider>,
  ))
  const session = beginTurn(createSession('project', 'codex', false), 'Hello')
  const { id } = session
  const key = daemonKeys.session('host', id)
  const current = () => cache.getQueryData<AgentSession>(key)!
  let sequence = 0
  const wire = (kind: string, payload: SequencedEvent['event']['payload']): SequencedEvent => ({
    sessionId: id, runtimeId: 'r', epoch: 'e', sequence: ++sequence, event: { kind, payload },
  })
  const question = (requestId: string) => wire('userInputRequested', {
    requestId, questions: [{ id: 'q', question: 'Where?' }],
  })
  const first = wire('permission', { requestId: 'p1' })
  const detail = reduceRuntimeEvent(session, first).session
  const summary = { ...detail, detail_loaded: false, runtime_event_cursor: null, messages: [], turns: [] }
  client.request.mockResolvedValueOnce({ type: 'session', session: detail })
  client.request.mockResolvedValueOnce({
    type: 'sessionRuntime', runtimeId: 'r', supportsSteer: true, pendingChallenges: [first],
  }).mockResolvedValue({ type: 'ack' })
  await act(async () => { await runtime.attachSession(summary) })
  expect(client.request.mock.calls[0]?.[0]).toEqual({ type: 'hydrateSession', sessionId: id })
  const [, , emit, restore] = client.subscribe.mock.calls[0]!
  expect(runtime.permissions[id]?.requestId).toBe('p1')
  await act(async () => {
    const reply = runtime.respond(id, 'p1', 'allow')
    emit(wire('permission', { requestId: 'p2' }))
    await reply
  })
  expect(runtime.permissions[id]?.requestId).toBe('p2')
  expect(current().status).toBe('waiting')

  const prompt = question('q1')
  const snapshot = reduceRuntimeEvent(current(), prompt).session
  cache.setQueryData(key, snapshot)
  const attached = { type: 'sessionRuntime' as const, runtimeId: 'r', supportsSteer: true, pendingChallenges: [prompt] }
  act(() => restore!(snapshot, attached))
  expect(runtime.permissions[id]).toBeUndefined()
  const original = runtime.userInputs[id]
  expect(original?.requestId).toBe('q1')
  act(() => restore!(snapshot, attached))
  expect(runtime.userInputs[id]).toBe(original)
  await act(async () => {
    const reply = runtime.respondUserInput(id, 'q1', [])
    emit(question('q2'))
    await reply
  })
  expect(runtime.userInputs[id]?.requestId).toBe('q2')
  expect(current().status).toBe('waiting')
  await act(async () => { await runtime.respondUserInput(id, 'q2', []) })
  expect(runtime.userInputs[id]).toBeUndefined()
  expect(current().status).toBe('working')
  act(() => restore!(snapshot, { ...attached, runtimeId: 'next', pendingChallenges: [] }))
  expect(runtime.runtimes[id]?.runtimeId).toBe('next')
  const replacement = client.subscribe.mock.calls[1]![3]!
  act(() => replacement(snapshot, { ...attached, runtimeId: null }))
  expect(runtime.runtimes[id]).toBeUndefined()
})
