import { describe, expect, test } from 'bun:test'

import { activitiesForBlock, reduceRuntimeEvent, reduceRuntimeEventBatch, restoredChallenges } from './event-reducer'
import { activityDisclosureSections, assistantResponseFooters } from './transcript-presentation'
import type { AgentSession, SequencedEvent } from './generated'

const clock = {
  nowSeconds: () => 200,
  nowMillis: () => 200_000,
  randomUUID: (() => {
    let id = 0
    return () => `00000000-0000-4000-8000-${String(++id).padStart(12, '0')}`
  })(),
}

const SUBMISSION = {
  message: 'Second prompt',
  turnId: '10000000-0000-4000-8000-000000000002',
  messageId: '20000000-0000-4000-8000-000000000002',
}

test('attachment restores only pending controls covered by this snapshot', () => {
  const current = apply(runningSession(), 'turnStarted', null)
  const permission = event('permission', { requestId: 'approval', title: 'Allow?' })
  const input = event('userInputRequested', {
    requestId: 'input', questions: [{ id: 'q', header: 'Select', question: 'Which?', options: [] }],
  })
  const cursor = current.runtime_event_cursor
  expect(restoredChallenges(current, 'runtime', [
    permission, input, { ...permission, sequence: 2, event: { ...permission.event, payload: { requestId: 'later' } } },
  ])).toMatchObject({ permission: { requestId: 'approval' }, userInput: { requestId: 'input' } })
  expect(current.runtime_event_cursor).toBe(cursor)
  expect(restoredChallenges(current, 'runtime', [
    { ...permission, sessionId: 'other' }, { ...permission, epoch: 'old' },
    { ...permission, runtimeId: 'old' }, { ...permission, sequence: 2 },
  ]).permission).toBeUndefined()
  expect(restoredChallenges(current, 'runtime', undefined)).toEqual({})
  expect(restoredChallenges(idleSession(), 'runtime', [permission])).toEqual({})
})

describe('promptSubmitted', () => {
  test('a client following the runtime mirrors another client’s submission under its ids', () => {
    // The desktop stayed attached to the idle runtime after the first turn;
    // the phone then submitted the second prompt.
    const result = reduceRuntimeEvent(idleSession(), event('promptSubmitted', SUBMISSION), clock)
    const session = result.session

    expect(session.status).toBe('connecting')
    expect(session.turns).toHaveLength(2)
    expect(session.turns.at(-1)).toMatchObject({
      id: SUBMISSION.turnId,
      turn_count: 2,
      status: 'running',
      provider_turn_started: false,
    })
    expect(session.messages.at(-1)).toMatchObject({
      id: SUBMISSION.messageId,
      turn_id: SUBMISSION.turnId,
      role: 'user',
      content: 'Second prompt',
    })

    // The provider's start confirms that turn instead of inventing one, so
    // the reply streams under the prompt that asked for it.
    const started = apply(session, 'turnStarted', null)
    expect(started.turns).toHaveLength(2)
    expect(started.turns.at(-1)?.provider_turn_started).toBe(true)
    const replied = apply(started, 'textDelta', 'Sure.')
    expect(replied.messages.map((message) => message.role)).toEqual([
      'user',
      'assistant',
      'user',
      'assistant',
    ])
    expect(replied.messages.at(-1)?.turn_id).toBe(SUBMISSION.turnId)
  })

  test('the submitting client’s own echo changes nothing', () => {
    const session = runningSession()
    const result = reduceRuntimeEvent(
      session,
      event('promptSubmitted', {
        message: 'Go',
        turnId: SUBMISSION.turnId,
        messageId: SUBMISSION.messageId,
      }),
      clock,
    )

    expect(result.session.turns).toEqual(session.turns)
    expect(result.session.messages).toEqual(session.messages)
    expect(result.session.status).toBe('connecting')
  })

  test('a provider-started turn without a prompt receives the submitted message', () => {
    const session: AgentSession = {
      ...idleSession(),
      status: 'working',
      turns: [
        ...idleSession().turns,
        {
          id: 'provider-turn',
          turn_count: 2,
          status: 'running',
          provider_turn_started: true,
          provider_resume_at: null,
          started_at: 150,
          completed_at: null,
        },
      ],
    }
    const result = reduceRuntimeEvent(session, event('promptSubmitted', SUBMISSION), clock)

    expect(result.session.turns).toHaveLength(2)
    expect(result.session.messages.at(-1)).toMatchObject({
      id: SUBMISSION.messageId,
      turn_id: 'provider-turn',
      role: 'user',
      content: 'Second prompt',
    })
  })

  test('names an unnamed task after its first submitted prompt', () => {
    const session: AgentSession = { ...idleSession(), messages: [], turns: [] }
    const result = reduceRuntimeEvent(
      session,
      event('promptSubmitted', { ...SUBMISSION, message: 'Add a dark mode toggle to settings' }),
      clock,
    )

    expect(result.session.auto_title).toBe('Add a dark mode toggle to settings')
    expect(result.session.turns.at(-1)?.turn_count).toBe(1)
  })
})

test('MCP tool identity survives partial updates and stays separate in expanded details', () => {
  const call = {
    id: 'tool-1', source_id: 'call-1', kind: 'tool' as const,
    title: 'List running apps via CUA', detail: null,
    tool_name: 'js', mcp_server: 'launcher_js_repl', arguments: '{}',
    failed: false, complete: false,
  }
  const started = apply(runningSession(), 'richActivity', call)
  const completed = apply(started, 'richActivity', {
    ...call, id: 'update-1', tool_name: null, mcp_server: null, arguments: null,
    output: '2 apps', complete: true,
  })
  const content = completed.transcript_blocks[0]!.content
  if (content.kind !== 'activities') throw new Error('Expected an activity block')
  const item = content.data[0]!
  expect(item.id).toBe('tool-1')
  expect(item.title).toBe('List running apps via CUA')
  expect(activityDisclosureSections(item)).toEqual([
    { kind: 'mcp-server', label: 'MCP server', content: 'launcher_js_repl' },
    { kind: 'tool-name', label: 'Tool', content: 'js' },
    { kind: 'arguments', label: 'Arguments', content: '{}' },
    { kind: 'output', label: 'Output', content: '2 apps' },
  ])
  expect(activityDisclosureSections({
    ...call, mcp_server: null, tool_name: 'read_file', arguments: null, detail: 'Permission denied',
  })).toEqual([
    { kind: 'tool-name', label: 'Tool', content: 'read_file' },
    { kind: 'detail', label: null, content: 'Permission denied' },
  ])
})

test('interleaved tool completions preserve the parent message, including whitespace', () => {
  const tool = (id: string, complete: boolean) => event('activity', { id, title: 'Agent', kind: 'tool', complete })
  const { session } = reduceRuntimeEventBatch(runningSession(), [
    tool('first', false), tool('second', false),
    event('textDelta', '**one'), tool('first', true),
    event('textDelta', ' '), tool('second', true),
    event('textDelta', 'two**'), event('turnFinished', { success: true }),
  ], clock)
  expect(session.messages.map((message) => message.content)).toEqual(['Go', '**one two**'])
  expect(assistantResponseFooters(session).get(1)?.content).toBe('**one two**')
  expect(activitiesForBlock(session.transcript_blocks[0]!).every((item) => item.complete)).toBe(true)
})

test('a new tool separates parent comments from the answer even if the title repeats', () => {
  const { session } = reduceRuntimeEventBatch(runningSession(), [
    event('activity', { id: 'a', title: 'Agent', kind: 'tool' }),
    event('textDelta', 'Interim progress'),
    event('activity', { id: 'b', title: 'Agent', kind: 'tool' }),
    event('textDelta', 'Answer'), event('turnFinished', { success: true }),
  ], clock)
  expect(session.transcript_blocks.map((block) => block.after_message)).toEqual([1, 2])
  expect(assistantResponseFooters(session).get(2)?.content).toBe('Answer')
})

test('reasoning separators stay inside live reasoning without splitting an answer', () => {
  const { session } = reduceRuntimeEventBatch(runningSession(), [
    event('reasoningDelta', 'First'),
    event('reasoningDelta', '\n\n'),
    event('reasoningDelta', 'Second'),
    event('textDelta', '前半句'),
    event('reasoningDelta', '\n\n'),
    event('textDelta', '后半句'),
    event('reasoningDelta', 'Review'),
    event('textDelta', 'Final'),
  ], clock)
  expect(session.messages.map((message) => message.content)).toEqual(['Go', '前半句后半句', 'Final'])
  expect(session.transcript_blocks.map((block) => block.after_message)).toEqual([1, 2])
  expect(session.transcript_blocks.flatMap(activitiesForBlock).map((item) => item.reasoning?.content))
    .toEqual(['First\n\nSecond', 'Review'])
})

test('a batch finishes streamed reasoning and text without mutating the previous session', () => {
  const before = apply(runningSession(), 'reasoningDelta', 'First')
  const { session } = reduceRuntimeEventBatch(before, [
    event('reasoningDelta', ' thought'),
    event('textDelta', 'An'),
    event('textDelta', ' answer'),
    event('turnFinished', { success: true }),
  ], clock)

  expect(activitiesForBlock(before.transcript_blocks[0]!)[0]).toMatchObject({
    complete: false, reasoning: { content: 'First' },
  })
  expect(activitiesForBlock(session.transcript_blocks[0]!)[0]).toMatchObject({
    complete: true, reasoning: { content: 'First thought' },
  })
  expect(before.turns[0]?.status).toBe('running')
  expect(session.turns[0]?.status).toBe('completed')
  expect(before.messages).toHaveLength(1)
  expect(session.messages[0]).toBe(before.messages[0])
  expect(session.messages.at(-1)).toMatchObject({ content: 'An answer', streaming: false })
})

function apply(session: AgentSession, kind: string, payload: unknown) {
  return reduceRuntimeEvent(session, event(kind, payload), clock).session
}

function event(kind: string, payload: unknown): SequencedEvent {
  return {
    sessionId: 'session',
    runtimeId: 'runtime',
    epoch: 'epoch',
    sequence: 1,
    event: { kind, payload: payload as never },
  }
}

/** One completed turn, runtime still attached, nothing running. */
function idleSession(): AgentSession {
  return {
    ...runningSession(),
    status: 'idle',
    messages: [
      {
        id: 'message',
        turn_id: 'turn',
        role: 'user',
        content: 'Go',
        created_at: 100,
        streaming: false,
      },
      {
        id: 'reply',
        turn_id: 'turn',
        role: 'assistant',
        content: 'Done',
        created_at: 110,
        streaming: false,
      },
    ],
    turns: [
      {
        id: 'turn',
        turn_count: 1,
        status: 'completed',
        provider_turn_started: true,
        provider_resume_at: null,
        started_at: 100,
        completed_at: 110,
      },
    ],
  }
}

function runningSession(): AgentSession {
  return {
    id: 'session',
    title: 'New task',
    project_id: 'project',
    workspace: { kind: 'local' },
    provider: 'codex',
    runtime_mode: 'fullAccess',
    status: 'connecting',
    created_at: 100,
    updated_at: 100,
    provider_cursor: null,
    messages: [
      {
        id: 'message',
        turn_id: 'turn',
        role: 'user',
        content: 'Go',
        created_at: 100,
        streaming: false,
      },
    ],
    transcript_blocks: [],
    turns: [
      {
        id: 'turn',
        turn_count: 1,
        status: 'running',
        provider_turn_started: false,
        provider_resume_at: null,
        started_at: 100,
        completed_at: null,
      },
    ],
  }
}

describe('daemon provider receipts', () => {
  test('replay and independent subscribers preserve a single submission identity', () => {
    const original = runningSession()
    const turnId = original.turns.at(-1)!.id
    const q = { id: 'stable', content: 'expanded', display_content: '/fix', created_at: 10 }
    const queued = { turnId, submission: q, outcome: 'queued' }
    for (let subscriber = 0; subscriber < 2; subscriber++) {
      const copy = apply(apply(original, 'steerReceipt', queued), 'steerReceipt', queued)
      expect(copy.queued_messages).toEqual([q])
      const accepted = { turnId, submission: { ...q, id: 'ok' }, outcome: 'accepted' }
      const result = apply(apply(copy, 'steerReceipt', accepted), 'steerReceipt', accepted)
      expect(result.messages.filter((m) => m.id === 'ok')).toHaveLength(1)
      expect(result.messages.at(-1)).toMatchObject({ content: 'expanded', display_content: '/fix', turn_id: turnId })
    }
    expect(original.queued_messages ?? []).toEqual([])
    const unknown = reduceRuntimeEvent(original, event('steerReceipt', { ...queued, outcome: 'unconfirmed', reason: 'offline' }), clock)
    expect(unknown.error).toBe('offline')
    expect(unknown.session.queued_messages ?? []).toEqual([])
  })

  test('stale steer replies never remove a queued message or end the next stream', () => {
    const original = runningSession()
    const turnId = original.turns.at(-1)!.id
    const submission = { id: 'q', content: 'follow up', created_at: 5 }
    const settled = apply(original, 'turnFinished', { success: true })
    const receipt = { turnId, submission, outcome: 'queued' }
    const late = reduceRuntimeEvent(settled, event('steerReceipt', receipt), clock)
    expect(late.queueReady).toBe(true)
    const stale = apply(late.session, 'steerReceipt', { ...receipt, outcome: 'pending' })
    expect(stale.queued_messages).toEqual([submission])
    expect(stale.pending_steers).toBeUndefined()
    const unknown = apply(stale, 'steerReceipt', { ...receipt, outcome: 'unconfirmed' })
    expect(unknown.queued_messages).toEqual([])
    expect(unknown.messages.at(-1)?.role).toBe('system')
  })

  test('a successful runtime connection refreshes the owner without altering the native cursor', () => {
    const original = { ...runningSession(), provider_instance_id: 'previous' }
    const cursor = { provider: 'codex', threadId: 'native' } as const
    const frame = event('connected', cursor)
    frame.event.providerInstanceId = 'current'
    const result = reduceRuntimeEvent(original, frame, clock).session
    expect(result.provider_instance_id).toBe('current')
    expect(result.provider_cursor).toEqual(cursor)
    expect(original.provider_instance_id).toBe('previous')
  })

  test('a warm prompt uses the captured presentation and consumes the same queue entry', () => {
    const session = idleSession()
    session.queued_messages = [{ id: SUBMISSION.messageId, content: 'expanded', display_content: '/typed', created_at: 1 }]
    const next = apply(session, 'promptSubmitted', { ...SUBMISSION, message: 'expanded' })
    expect(next.messages.at(-1)).toMatchObject({ content: 'expanded', display_content: '/typed' })
    expect(next.queued_messages).toEqual([])
    expect(session.queued_messages).toHaveLength(1)
    const warm = apply(idleSession(), 'promptSubmitted', { ...SUBMISSION, context: { displayContent: 'typed', attachments: [] } })
    expect(warm.messages.at(-1)?.display_content).toBe('typed')
  })

  test('withdrawing an old approval keeps the newer one interactive', () => {
    const request = (requestId: string) => event('permission', { requestId, title: 'Allow?', options: [] })
    const resolved = (requestId: string) => event('requestResolved', { requestId })
    const session = runningSession()
    const live = reduceRuntimeEventBatch(session, [request('a'), request('b'), resolved('a')], clock)
    expect(live.permission?.requestId).toBe('b')
    expect(live.session.status).toBe('waiting')
    const done = reduceRuntimeEventBatch(session, [request('b'), resolved('b')], clock)
    expect(done.permission).toBeNull()
    expect(done.session.status).toBe('working')
  })
})
