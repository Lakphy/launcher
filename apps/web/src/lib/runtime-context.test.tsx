import { reduceRuntimeEvent, type AgentSession, type LauncherClient, type SequencedEvent } from '@launcher/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, test, vi } from 'vitest'
import { beginTurn, createSession, daemonKeys } from './daemon-api'
import { RuntimeProvider, useRuntime } from './runtime-context'

const client = vi.hoisted(() => ({
  connected: true,
  daemonInfo: { capabilities: [] as string[] },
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
  const beforeReply = client.request.mock.calls.length
  // A prompt with the same provider id may now belong to a new runtime.
  await runtime.respond(id, 'p1', 'allow', { ...runtime.permissions[id]! })
  expect(client.request.mock.calls.length).toBe(beforeReply)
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

test('a pending option save preserves live frames and a rename skips the provider', async ({ onTestFinished }) => {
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
  const session = beginTurn(createSession('project', 'codex', false), '/review', [], undefined, 'expanded')
  expect(session.messages[0]).toMatchObject({ content: 'expanded', display_content: '/review' })
  const key = daemonKeys.session('host', session.id)
  const current = () => cache.getQueryData<AgentSession>(key)!
  cache.setQueryData(key, session)
  let finish!: () => void
  const apply = new Promise<void>((resolve) => { finish = resolve })
  client.request.mockImplementation(async (command) => {
    if (command.type === 'attachSession') return { type: 'sessionRuntime', runtimeId: 'r', supportsSteer: true }
    if (command.type === 'applyOptions') {
      await apply
      return { type: 'optionsApplied', applied: true, revision: 1 }
    }
    if (command.type === 'saveTaskState') return { type: 'taskStateSaved', sessions: command.sessions }
    throw new Error(command.type)
  })
  await act(async () => { await runtime.attachSession(session) })
  const emit = client.subscribe.mock.calls[0]![2]
  await act(async () => {
    const change = runtime.saveSession({ ...session, runtime_mode: 'ask' })
    emit({ sessionId: session.id, runtimeId: 'r', epoch: 'e', sequence: 1,
      event: { kind: 'permission', payload: { requestId: 'p1' } } })
    finish()
    await change
  })
  expect(current()).toMatchObject({ status: 'waiting', runtime_mode: 'ask' })
  await act(async () => { await runtime.saveSession({ id: session.id, title: 'rename' }) })
  expect(current()).toMatchObject({ title: 'rename', runtime_mode: 'ask', status: 'waiting' })
  const cold = { ...current(), id: 'uncached', title: 'Before' }
  client.request.mockResolvedValueOnce({ type: 'session', session: cold })
  await act(async () => { await runtime.saveSession({ id: cold.id, title: 'After' }) })
  expect(client.request.mock.calls.at(-1)?.[0]).toMatchObject({
    type: 'saveTaskState', sessions: [{ ...cold, title: 'After', updated_at: expect.any(Number) }],
  })
  expect(client.request.mock.calls.filter(([cmd]) => cmd.type === 'applyOptions')).toHaveLength(1)

  client.daemonInfo.capabilities.push('providerReceipts')
  onTestFinished(() => { client.daemonInfo.capabilities.length = 0 })
  const queued = { id: 'existing', content: 'expanded', display_content: '/go', created_at: 99 }
  cache.setQueryData(key, { ...current(), queued_messages: [queued] })
  client.request.mockClear().mockRejectedValueOnce(new Error('busy'))
  await expect(runtime.steerPrompt(current(), '/go', [], 'expanded', queued)).rejects.toThrow('busy')
  expect(current().queued_messages).toEqual([queued])
  expect(client.request).toHaveBeenCalledTimes(1)
  expect(client.request.mock.calls[0]![0]).toMatchObject({
    type: 'steer', submission: queued, context: { expected: { mode: 'ask' }, revision: 1 },
  })
})


test('a managed attachment loads effective access and leaves the queue to the daemon', async ({ onTestFinished }) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  client.subscribe.mockClear()
  client.request.mockReset()
  client.daemonInfo.capabilities.push('daemonRuntime', 'providerReceipts')
  const root = createRoot(document.createElement('div'))
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  onTestFinished(() => {
    act(() => root.unmount())
    cache.clear()
    client.daemonInfo.capabilities.length = 0
    vi.unstubAllGlobals()
  })
  let runtime!: ReturnType<typeof useRuntime>
  function Probe() { runtime = useRuntime(); return null }
  await act(async () => root.render(
    <QueryClientProvider client={cache}>
      <RuntimeProvider><Probe /></RuntimeProvider>
    </QueryClientProvider>,
  ))
  const session = beginTurn(createSession('project', 'codex', false), 'test')
  const key = daemonKeys.session('host', session.id)
  const queued = { id: 'existing', content: 'next task', created_at: 99 }
  cache.setQueryData(key, { ...session, queued_messages: [queued] })
  client.request.mockImplementation(async command => {
    if (command.type === 'attachSession') return { type: 'sessionRuntime', runtimeId: 'r', supportsSteer: true }
    if (command.type === 'readRuntimeOptions') return {
      type: 'runtimeOptions', revision: 7, restartRequired: false,
      options: { mode: 'ask', model: 'actual', serviceTier: null, reasoningEffort: null, contextWindow: null },
    }
    throw new Error(command.type)
  })
  await act(async () => { await runtime.attachSession(session) })
  const emit = client.subscribe.mock.calls[0]![2]
  await act(async () => {
    emit({ sessionId: session.id, runtimeId: 'r', epoch: 'e', sequence: 1,
      event: { kind: 'turnFinished', payload: { success: true } } })
  })
  expect(cache.getQueryData(key)).toMatchObject({ model: 'actual', runtime_mode: 'ask', queued_messages: [queued] })
  expect(client.request.mock.calls.map(([cmd]) => cmd.type)).toEqual(['attachSession', 'readRuntimeOptions'])
})
