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
vi.mock('@ui-sdk/react/toast', () => ({ toast: { error: vi.fn() } }))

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

test('child snapshots cover replayed output only, leaving main deltas intact', async ({ onTestFinished }) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  client.subscribe.mockClear()
  client.request.mockReset()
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
  const wire = (sequence: number, kind: string, payload: SequencedEvent['event']['payload']): SequencedEvent => ({
    sessionId: id, runtimeId: 'r', epoch: 'e', sequence, event: { kind, payload },
  })
  const child = { kind: 'subagent', providerId: 'one' }
  const snapshot = (sequence: number, output: string) => ({
    type: 'sessionRuntime' as const, runtimeId: 'r', supportsSteer: true, subagents: [
      wire(sequence, 'backgroundWork', {
        type: 'upsert', key: child, title: 'Review', status: 'running', background: true, output,
        canStop: true, controlId: 'control', startedAtMs: 10, updatedAtMs: 10,
      }),
    ],
  })
  const initial = reduceRuntimeEvent(session, wire(1, 'turnStarted', null)).session
  cache.setQueryData(key, initial)
  client.request.mockResolvedValueOnce(snapshot(3, 'first')).mockResolvedValue({ type: 'ack' })
  await act(async () => { await runtime.attachSession(initial) })
  const [, , emit, restore] = client.subscribe.mock.calls[0]!
  expect(current().runtime_event_cursor?.sequence).toBe(1)
  const agent = () => runtime.backgroundWork[id]![0]!
  expect(agent().output).toBe('first')
  act(() => {
    emit(wire(2, 'textDelta', 'main'))
    emit(wire(3, 'backgroundWork', { type: 'outputDelta', key: child, delta: 'first' }))
    emit(wire(4, 'availableCommands', []))
  })
  expect(agent().output).toBe('first')
  expect(current().messages.at(-1)?.content).toBe('main')
  act(() => restore!(current(), snapshot(6, 'first second')))
  expect(current().runtime_event_cursor?.sequence).toBe(4)
  const text = wire(5, 'textDelta', ' continues')
  const other = { kind: 'subagent', providerId: 'two' }
  const latest = wire(7, 'backgroundWork', { type: 'outputDelta', key: child, delta: ' third' })
  const finished = wire(10, 'turnFinished', { success: true })
  act(() => {
    emit(text)
    emit(wire(6, 'backgroundWork', { type: 'outputDelta', key: child, delta: ' second' }))
    emit(latest)
    emit(wire(8, 'backgroundWork', {
      type: 'upsert', key: other, title: 'Explore', status: 'running', background: false,
    }))
    emit(wire(9, 'backgroundWork', { type: 'outputDelta', key: other, delta: 'own output' }))
    // A refetch beats the 120 ms stream flush. Its transcript includes
    // the text and turn boundary, but none of the buffered child work.
    cache.setQueryData(key, reduceRuntimeEvent(reduceRuntimeEvent(current(), text).session, finished).session)
    emit(finished)
    emit(latest)
    emit(finished)
  })
  expect(current().runtime_event_cursor?.sequence).toBe(10)
  expect(current().messages.at(-1)?.content).toBe('main continues')
  expect(agent()).toMatchObject({ status: 'running', output: 'first second third' })
  expect(runtime.backgroundWork[id]![1]).toMatchObject({ status: 'completed', output: 'own output' })
  const delayed = Promise.withResolvers<unknown>()
  client.request.mockReturnValueOnce(delayed.promise)
  let stopping!: Promise<void>
  act(() => { stopping = runtime.stopBackgroundWork(id, agent()) })
  expect(client.request).toHaveBeenCalledWith({
    type: 'stopBackgroundWork', key: child, controlId: 'control',
  }, id, 'r')
  expect(agent().status).toBe('stopping')
  act(() => {
    emit(wire(11, 'backgroundWork', {
      type: 'upsert', key: child, title: 'Review', status: 'running', background: true,
      detail: 'Next turn', canStop: true, controlId: 'next', startedAtMs: 10, updatedAtMs: 15,
    }))
    emit(wire(12, 'availableCommands', []))
  })
  expect(agent().status).toBe('running')
  await act(async () => { await runtime.stopBackgroundWork(id, agent()) })
  await act(async () => {
    delayed.reject(new Error('Old transport error'))
    await stopping
    emit(wire(13, 'backgroundWork', {
      type: 'stopFailed', key: child, controlId: 'control', message: 'Old stop rejected',
    }))
    emit(wire(14, 'availableCommands', []))
  })
  expect(agent()).toMatchObject({ status: 'stopping', controlId: 'next', detail: 'Next turn' })
  act(() => {
    emit(wire(15, 'backgroundWork', {
      type: 'stopFailed', key: child, controlId: 'next', message: 'Stop rejected',
    }))
    emit(wire(16, 'availableCommands', []))
  })
  expect(agent()).toMatchObject({ status: 'running', detail: 'Stop rejected' })
})
