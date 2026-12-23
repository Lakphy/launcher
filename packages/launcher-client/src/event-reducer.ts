import type {
  ActivityItem,
  ActivityKind,
  AgentSession,
  AgentTurn,
  Message,
  QueuedMessage,
  TurnContext,
  ProviderResumeCursor,
  ReportedCommand,
  SequencedEvent,
  ThreadGoal,
  TranscriptBlock,
  TurnStatus,
} from './generated'

export interface PendingPermission {
  requestId: string
  title: string
  detail: string
  options: Array<{ id: string; label: string; allow: boolean }>
}

export interface PendingUserInput {
  requestId: string
  questions: Array<{
    id: string
    header: string
    question: string
    options: Array<{ label: string; description?: string }>
    multiSelect: boolean
  }>
}

export interface RuntimeEventResult {
  session: AgentSession
  permission?: PendingPermission | null
  userInput?: PendingUserInput | null
  settled: boolean
  /** The provider completed this turn before its final steer reached the daemon. */
  queueReady?: boolean
  removeRuntime: boolean
  error?: string
}

export interface ReducerClock {
  nowSeconds: () => number
  nowMillis: () => number
  randomUUID: () => string
}

const defaultClock: ReducerClock = {
  nowSeconds: () => Math.floor(Date.now() / 1_000),
  nowMillis: () => Date.now(),
  randomUUID: () => crypto.randomUUID(),
}

/** Structural-sharing draft state for a single reduce pass (or batch).
 * Untouched historical turns, messages, and transcript blocks retain their
 * exact object identities so React/UI memoization stays hot during streaming. */
interface SessionDraft {
  session: AgentSession
  clonedTurns: Set<number>
  clonedMessages: Set<number>
  clonedBlocks: Set<number>
}

function createDraft(current: AgentSession): SessionDraft {
  return {
    session: {
      ...current,
      messages: current.messages.slice(),
      transcript_blocks: current.transcript_blocks.slice(),
      turns: current.turns.slice(),
    },
    clonedTurns: new Set(),
    clonedMessages: new Set(),
    clonedBlocks: new Set(),
  }
}

function mutableMessage(draft: SessionDraft, index: number, message: Message): Message {
  if (draft.clonedMessages.has(index)) return message
  const copy = { ...message }
  draft.session.messages[index] = copy
  draft.clonedMessages.add(index)
  return copy
}

function mutableBlockActivities(draft: SessionDraft, blockIndex: number): ActivityItem[] {
  const existing = draft.session.transcript_blocks[blockIndex]
  if (!existing) throw new RangeError(`Missing transcript block at index ${blockIndex}`)
  if (draft.clonedBlocks.has(blockIndex) && existing.content.kind === 'activities') {
    return existing.content.data
  }
  const activities = activitiesForBlock(existing).slice()
  draft.session.transcript_blocks[blockIndex] = {
    ...existing,
    content: { kind: 'activities', data: activities },
  }
  draft.clonedBlocks.add(blockIndex)
  return activities
}

export function reduceRuntimeEvent(
  current: AgentSession,
  wire: SequencedEvent,
  clock: ReducerClock = defaultClock,
  processExitError: string | null = null,
): RuntimeEventResult {
  const draft = createDraft(current)
  const result: RuntimeEventResult = {
    session: draft.session,
    settled: false,
    removeRuntime: false,
  }
  applyEventToDraft(draft, wire, result, clock, processExitError)
  return result
}

/** Hydration includes the original event cursor but no pending controls.
 * Recover only those controls; newer events are handled by normal replay. */
export function restoredChallenges(
  current: AgentSession,
  runtimeId: string,
  pending: readonly SequencedEvent[] | undefined,
): Pick<RuntimeEventResult, 'permission' | 'userInput'> {
  const cursor = current.runtime_event_cursor
  if (!pending?.length || !cursor || cursor.runtime_id !== runtimeId || !activeTurn(current)) return {}
  const covered = pending.filter(({ sessionId, runtimeId: id, epoch, sequence, event }) =>
    sessionId === current.id && id === runtimeId && epoch === cursor.epoch &&
    sequence <= cursor.sequence && (event.kind === 'permission' || event.kind === 'userInputRequested'),
  )
  const { permission, userInput } = reduceRuntimeEventBatch(current, covered)
  return { permission, userInput }
}

export function reduceRuntimeEventBatch(
  current: AgentSession,
  wires: readonly SequencedEvent[],
  clock: ReducerClock = defaultClock,
  processExitError: string | null = null,
): RuntimeEventResult {
  if (wires.length === 0) {
    return { session: current, settled: false, removeRuntime: false }
  }
  const draft = createDraft(current)
  const result: RuntimeEventResult = {
    session: draft.session,
    settled: false,
    removeRuntime: false,
  }
  for (const wire of wires) {
    applyEventToDraft(draft, wire, result, clock, processExitError)
  }
  return result
}

function applyEventToDraft(
  draft: SessionDraft,
  wire: SequencedEvent,
  result: RuntimeEventResult,
  clock: ReducerClock,
  processExitError: string | null,
) {
  const { session } = draft
  const { kind, payload } = wire.event

  session.runtime_event_cursor = {
    runtime_id: wire.runtimeId,
    epoch: wire.epoch,
    sequence: wire.sequence,
  }

  switch (kind) {
    case 'connected':
      if (wire.event.providerInstanceId) session.provider_instance_id = wire.event.providerInstanceId
      session.provider_cursor = (payload as ProviderResumeCursor | null) ?? null
      if (
        session.provider_cursor?.provider === 'claude'
          && session.provider_cursor.resumeAt
      ) {
        const turn = mutableActiveTurn(draft)
        if (turn) turn.provider_resume_at = session.provider_cursor.resumeAt
      }
      if (session.status === 'connecting') session.status = 'working'
      break
    case 'agentPresetSelected':
      session.agent_preset = typeof payload === 'string' ? payload : null
      break
    case 'autoTitleUpdated':
      session.auto_title = typeof payload === 'string' && payload.trim() ? payload.trim() : null
      break
    case 'availableCommands':
      if (Array.isArray(payload)) session.available_commands = payload as ReportedCommand[]
      break
    case 'promptSubmitted': {
      const value = asRecord(payload)
      if (!value || typeof value.message !== 'string') break
      adoptSubmittedPrompt(
        draft,
        value.message,
        typeof value.turnId === 'string' ? value.turnId : clock.randomUUID(),
        typeof value.messageId === 'string' ? value.messageId : clock.randomUUID(),
        clock,
      )
      const index = session.messages.findIndex((m) => m.id === value.messageId)
      if (index >= 0) {
        const queued = session.queued_messages?.find((q) => q.id === value.messageId)
        const context = value.context as TurnContext | undefined
        if (queued || context) {
          const user = mutableMessage(draft, index, session.messages[index]!)
          user.display_content = queued?.display_content ?? context?.displayContent ?? null
          user.attachments = queued?.attachments ?? context?.attachments ?? []
        }
        if (queued) session.queued_messages = session.queued_messages?.filter((m) => m.id !== queued.id)
      }
      break
    }
    case 'accessModeAdjusted': {
      const value = asRecord(payload)
      if (value) result.error = 'Provider access adjusted from ' + value.requested + ' to ' + value.effective
      break
    }
    case 'requestResolved': {
      const id = asRecord(payload)?.requestId
      if (result.permission?.requestId === id) result.permission = null
      if (result.userInput?.requestId === id) result.userInput = null
      if (!asRecord(payload)?.stillWaiting && !result.permission && !result.userInput && session.status === 'waiting') session.status = 'working'
      break
    }
    case 'steerUnconfirmed':
      result.error = String(asRecord(payload)?.reason ?? 'Delivery unconfirmed')
      break
    case 'steerReceipt': {
      const receipt = asRecord(payload)
      const q = receipt?.submission as QueuedMessage | undefined
      if (!q?.id || session.messages.some((m) => m.id === q.id)) break
      const active = activeTurn(session)?.id === receipt?.turnId
      if (!active && (receipt?.outcome === 'pending' || receipt?.outcome === 'accepted')) break
      session.pending_steers = session.pending_steers?.filter((m) => m.id !== q.id)
      if (!session.pending_steers?.length) delete session.pending_steers
      if (receipt?.outcome === 'pending') {
        session.pending_steers = [...(session.pending_steers ?? []), q]
        session.queued_messages = session.queued_messages?.filter((m) => m.id !== q.id)
      } else if (receipt?.outcome === 'accepted' && activeTurn(session)?.id === receipt.turnId) {
        completeReasoning(draft)
        finishStreamingMessages(draft)
        session.messages.push({ ...q, role: 'user', turn_id: String(receipt.turnId), streaming: false })
        session.queued_messages = session.queued_messages?.filter((m) => m.id !== q.id)
      } else if (receipt?.outcome === 'queued' && !session.queued_messages?.some((m) => m.id === q.id)) {
        session.queued_messages = [...(session.queued_messages ?? []), q]
        const last = session.turns.at(-1)
        if (session.status === 'idle' && last?.status === 'completed' && last.id === receipt.turnId) {
          result.queueReady = true
        }
      } else if (receipt?.outcome === 'unconfirmed') {
        result.error = String(receipt.reason ?? 'Delivery unconfirmed')
        session.queued_messages = session.queued_messages?.filter((m) => m.id !== q.id)
        if (active) {
          finishStreamingMessages(draft)
          completeReasoning(draft)
        }
        session.messages.push({
          id: q.id, turn_id: String(receipt.turnId), created_at: q.created_at, role: 'system', streaming: false,
          content: 'Delivery unconfirmed. Check the provider before resending. ' + (q.display_content ?? q.content),
          attachments: q.attachments,
        })
      }
      break
    }
    case 'turnStarted': {
      const turn = mutableActiveTurn(draft)
      if (turn) {
        turn.provider_turn_started = true
        if (session.status !== 'waiting') session.status = 'working'
      } else if (
        (session.provider === 'codex' || session.provider === 'claude' || session.provider === 'openCode')
        && !['connecting', 'working', 'waiting', 'background'].includes(session.status)
      ) {
        const nextIndex = session.turns.length
        session.turns.push({
          id: clock.randomUUID(),
          turn_count: nextIndex + 1,
          status: 'running',
          provider_turn_started: true,
          provider_resume_at: null,
          started_at: clock.nowSeconds(),
          completed_at: null,
        })
        draft.clonedTurns.add(nextIndex)
        session.status = 'working'
      }
      break
    }
    case 'turnParked': {
      if (!activeTurn(session)) break
      finishStreamingMessages(draft)
      completeActivities(draft)
      session.status = 'background'
      break
    }
    case 'textDelta':
      if (typeof payload === 'string' && acceptTurnOutput(draft)) {
        appendText(draft, payload, clock)
      }
      break
    case 'reasoningDelta':
      if (typeof payload === 'string' && acceptTurnOutput(draft)) {
        appendReasoning(draft, payload, clock)
      }
      break
    case 'activity': {
      const value = asRecord(payload)
      if (!acceptTurnOutput(draft) || !value || typeof value.title !== 'string') break
      upsertActivity(
        draft,
        {
          id: clock.randomUUID(),
          source_id: typeof value.id === 'string' ? value.id : null,
          kind: isActivityKind(value.kind) ? value.kind : 'tool',
          title: value.title,
          detail: typeof value.detail === 'string' ? value.detail : null,
          arguments: null,
          output: null,
          image_urls: [],
          failed: false,
          complete: value.complete === true,
          file_changes: [],
          display_target: null,
          display_description: null,
          reasoning: null,
        },
        clock,
      )
      break
    }
    case 'richActivity':
      if (acceptTurnOutput(draft) && asRecord(payload)) {
        upsertActivity(draft, payload as ActivityItem, clock)
      }
      break
    case 'permission': {
      const value = asRecord(payload)
      if (!acceptTurnOutput(draft) || !value || typeof value.requestId !== 'string') break
      result.permission = {
        requestId: value.requestId,
        title: typeof value.title === 'string' ? value.title : 'Permission required',
        detail: typeof value.detail === 'string' ? value.detail : '',
        options: Array.isArray(value.options)
          ? value.options.filter(isPermissionOption)
          : [],
      }
      session.status = 'waiting'
      break
    }
    case 'userInputRequested': {
      const value = asRecord(payload)
      if (!acceptTurnOutput(draft) || !value || typeof value.requestId !== 'string') break
      const questions = Array.isArray(value.questions)
        ? value.questions.map(asUserInputQuestion).filter((question) => question !== null)
        : []
      if (!questions.length) break
      result.userInput = { requestId: value.requestId, questions }
      session.status = 'waiting'
      break
    }
    case 'usageUpdated': {
      const value = asRecord(payload)
      if (!value) break
      const previous = session.context_usage ?? { tokens: 0, window: null }
      session.context_usage = {
        tokens:
          typeof value.contextTokens === 'number' ? value.contextTokens : previous.tokens,
        window:
          typeof value.contextWindow === 'number'
            ? value.contextWindow
            : previous.window,
      }
      break
    }
    case 'goalUpdated': {
      const goal = asThreadGoal(payload)
      if (goal && session.messages.length === 0) {
        setTitleFromPrompt(session, goal.objective)
      }
      session.thread_goal = goal
      break
    }
    case 'turnFinished': {
      const value = asRecord(payload)
      const success = value?.success === true
      if (
        settleTurn(
          draft,
          value?.interrupted === true ? 'interrupted' : success ? 'completed' : 'failed',
          typeof value?.summary === 'string' ? value.summary : null,
          clock,
        )
      ) {
        result.settled = true
      }
      result.permission = null
      result.userInput = null
      break
    }
    case 'error': {
      if (typeof payload !== 'string') break
      result.error = payload
      const pursuit = session.turns.at(-1)
      if (
        pursuit && pursuit.status === 'running'
        && !pursuit.provider_turn_started
        && !session.messages.some((message) => message.turn_id === pursuit.id)
      ) {
        session.turns.pop()
        if (['connecting', 'working', 'waiting', 'background'].includes(session.status)) {
          session.status = 'idle'
        }
        break
      }
      const turn = activeTurn(session)
      if (!turn || session.status === 'working') break
      const hasAssistant = session.messages.some(
        (message) => message.turn_id === turn.id && message.role === 'assistant',
      )
      session.status = 'failed'
      if (!hasAssistant) {
        const idx = session.messages.length
        session.messages.push({
          id: clock.randomUUID(),
          turn_id: turn.id,
          role: 'assistant',
          content: payload,
          created_at: clock.nowSeconds(),
          streaming: false,
        })
        draft.clonedMessages.add(idx)
      }
      break
    }
    case 'processExited':
      if (
        settleTurn(
          draft,
          'failed',
          processExitError ?? 'The agent exited before responding.',
          clock,
        )
      ) {
        result.settled = true
      }
      result.permission = null
      result.userInput = null
      result.removeRuntime = true
      break
    default:
      break
  }

  session.updated_at = clock.nowSeconds()
}

function asUserInputQuestion(value: unknown): PendingUserInput['questions'][number] | null {
  const question = asRecord(value)
  if (!question || typeof question.id !== 'string' || typeof question.question !== 'string') {
    return null
  }
  return {
    id: question.id,
    header: typeof question.header === 'string' ? question.header : 'Question',
    question: question.question,
    options: Array.isArray(question.options)
      ? question.options.flatMap((item) => {
          const option = asRecord(item)
          return option && typeof option.label === 'string'
            ? [{
                label: option.label,
                ...(typeof option.description === 'string'
                  ? { description: option.description }
                  : {}),
              }]
            : []
        })
      : [],
    multiSelect: question.multiSelect === true,
  }
}

function adoptSubmittedPrompt(
  draft: SessionDraft,
  message: string,
  turnId: string,
  messageId: string,
  clock: ReducerClock,
) {
  const { session } = draft
  const now = clock.nowSeconds()
  const active = activeTurn(session)
  if (active) {
    const hasPrompt = session.messages.some(
      (candidate) => candidate.turn_id === active.id && candidate.role === 'user',
    )
    if (hasPrompt) return
    const idx = session.messages.length
    session.messages.push({
      id: messageId,
      turn_id: active.id,
      role: 'user',
      content: message,
      created_at: now,
      streaming: false,
    })
    draft.clonedMessages.add(idx)
    return
  }
  setTitleFromPrompt(session, message)
  const turnIdx = session.turns.length
  session.turns.push({
    id: turnId,
    turn_count: turnIdx + 1,
    status: 'running',
    provider_turn_started: false,
    provider_resume_at: null,
    started_at: now,
    completed_at: null,
  })
  draft.clonedTurns.add(turnIdx)
  const msgIdx = session.messages.length
  session.messages.push({
    id: messageId,
    turn_id: turnId,
    role: 'user',
    content: message,
    created_at: now,
    streaming: false,
  })
  draft.clonedMessages.add(msgIdx)
  session.status = 'connecting'
  session.last_reply_at = now
}

function appendText(draft: SessionDraft, delta: string, clock: ReducerClock) {
  if (!delta) return
  completeReasoning(draft)
  const { session } = draft
  const lastIndex = session.messages.length - 1
  const previous = lastIndex >= 0 ? session.messages[lastIndex] : undefined
  if (previous?.role === 'assistant' && previous.streaming) {
    const msg = mutableMessage(draft, lastIndex, previous)
    msg.content += delta
  } else {
    const idx = session.messages.length
    session.messages.push({
      id: clock.randomUUID(),
      turn_id: activeTurn(session)?.id ?? null,
      role: 'assistant',
      content: delta,
      created_at: clock.nowSeconds(),
      streaming: true,
    })
    draft.clonedMessages.add(idx)
  }
}

function appendReasoning(draft: SessionDraft, delta: string, clock: ReducerClock) {
  const { session } = draft
  const existing = lastReasoningPosition(session)
  if (existing && !existing.activity.complete && existing.activity.reasoning) {
    const activities = mutableBlockActivities(draft, existing.blockIndex)
    activities[existing.activityIndex] = {
      ...existing.activity,
      reasoning: {
        ...existing.activity.reasoning,
        content: existing.activity.reasoning.content + delta,
        finished_at_ms: clock.nowMillis(),
      },
    }
    return
  }
  // A separator between reasoning parts only belongs to an open reasoning block.
  if (!delta.trim()) return
  finishStreamingMessages(draft)
  const now = clock.nowMillis()
  pushActivity(draft, {
    id: clock.randomUUID(),
    source_id: null,
    kind: 'reasoning',
    title: 'Reasoning',
    detail: null,
    arguments: null,
    output: null,
    image_urls: [],
    failed: false,
    complete: false,
    file_changes: [],
    display_target: null,
    display_description: null,
    reasoning: { content: delta, started_at_ms: now, finished_at_ms: now },
  })
}

function upsertActivity(
  draft: SessionDraft,
  incoming: ActivityItem,
  _clock: ReducerClock,
) {
  const { session } = draft
  const turnId = activeTurn(session)?.id
  for (let b = session.transcript_blocks.length - 1; b >= 0; b--) {
    if (session.transcript_blocks[b]!.turn_id !== turnId) break
    const rawActivities = activitiesForBlock(session.transcript_blocks[b]!)
    let matchIndex = -1
    for (let a = rawActivities.length - 1; a >= 0; a--) {
      const activity = rawActivities[a]!
      if (
        incoming.source_id
          ? activity.source_id === incoming.source_id
          : activity.title === incoming.title && !activity.complete
      ) {
        matchIndex = a
        break
      }
    }
    const matching = rawActivities[matchIndex]
    if (!matching) continue
    const activities = mutableBlockActivities(draft, b)
    const hasArguments = incoming.arguments != null
    activities[matchIndex] = {
      ...matching,
      ...incoming,
      id: matching.id,
      tool_name: incoming.tool_name ?? matching.tool_name,
      mcp_server: incoming.mcp_server ?? matching.mcp_server,
      detail: incoming.detail ?? matching.detail,
      arguments: incoming.arguments ?? matching.arguments,
      output: incoming.output ?? matching.output,
      output_ref: incoming.output == null ? matching.output_ref : incoming.output_ref,
      image_urls: incoming.image_urls?.length ? incoming.image_urls : matching.image_urls,
      file_changes: incoming.file_changes?.length
        ? incoming.file_changes
        : matching.file_changes,
      display_target:
        matching.display_target == null || hasArguments
          ? (incoming.display_target ?? matching.display_target)
          : matching.display_target,
      display_description:
        matching.display_description == null || hasArguments
          ? (incoming.display_description ?? matching.display_description)
          : matching.display_description,
      reasoning: incoming.reasoning ?? matching.reasoning,
    }
    return
  }
  // Only new activities introduce a boundary. A late tool result can
  // arrive in the middle of an unrelated text or reasoning stream.
  finishStreamingMessages(draft)
  completeReasoning(draft)
  pushActivity(draft, incoming)
}

function pushActivity(draft: SessionDraft, activity: ActivityItem) {
  const { session } = draft
  const afterMessage = session.messages.length
  const turnId = activeTurn(session)?.id ?? null
  const lastIndex = session.transcript_blocks.length - 1
  const last = lastIndex >= 0 ? session.transcript_blocks[lastIndex] : undefined
  if (last && last.after_message === afterMessage && last.turn_id === turnId) {
    mutableBlockActivities(draft, lastIndex).push(activity)
    return
  }
  const idx = session.transcript_blocks.length
  session.transcript_blocks.push({
    after_message: afterMessage,
    turn_id: turnId,
    content: { kind: 'activities', data: [activity] },
  })
  draft.clonedBlocks.add(idx)
}

function settleTurn(
  draft: SessionDraft,
  status: TurnStatus,
  fallback: string | null,
  clock: ReducerClock,
): boolean {
  finishStreamingMessages(draft)
  completeActivities(draft)
  const { session } = draft
  const turn = mutableActiveTurn(draft)
  if (!turn) return false
  const hasAssistant = session.messages.some(
    (message) => message.turn_id === turn.id && message.role === 'assistant',
  )
  if (!hasAssistant && status !== 'interrupted') {
    const idx = session.messages.length
    session.messages.push({
      id: clock.randomUUID(),
      turn_id: turn.id,
      role: 'assistant',
      content:
        fallback ??
        (status === 'completed'
          ? 'The turn completed without a text response.'
          : 'The turn stopped before a response.'),
      created_at: clock.nowSeconds(),
      streaming: false,
    })
    draft.clonedMessages.add(idx)
  }
  turn.status = status
  turn.completed_at = clock.nowSeconds()
  session.last_reply_at = turn.completed_at
  session.status = status === 'failed' ? 'failed' : 'idle'
  return true
}

function finishStreamingMessages(draft: SessionDraft) {
  const { messages } = draft.session
  for (const [i, message] of messages.entries()) {
    if (message.role === 'assistant' && message.streaming) {
      mutableMessage(draft, i, message).streaming = false
    }
  }
}

function completeReasoning(draft: SessionDraft) {
  const pos = lastReasoningPosition(draft.session)
  if (pos && !pos.activity.complete) {
    const activities = mutableBlockActivities(draft, pos.blockIndex)
    activities[pos.activityIndex] = { ...pos.activity, complete: true }
  }
}

function completeActivities(draft: SessionDraft) {
  const { transcript_blocks } = draft.session
  for (const [b, block] of transcript_blocks.entries()) {
    const raw = activitiesForBlock(block)
    if (!raw.some((activity) => !activity.complete)) continue
    const activities = mutableBlockActivities(draft, b)
    for (const [a, activity] of activities.entries()) {
      if (!activity.complete) {
        activities[a] = { ...activity, complete: true }
      }
    }
  }
}

function lastReasoningPosition(session: AgentSession) {
  const blockIndex = session.transcript_blocks.length - 1
  const block = session.transcript_blocks[blockIndex]
  if (!block || block.after_message !== session.messages.length || block.turn_id !== activeTurn(session)?.id) {
    return null
  }
  const activities = activitiesForBlock(block)
  const activityIndex = activities.length - 1
  const activity = activities[activityIndex]
  return activity?.reasoning ? { blockIndex, activityIndex, activity } : null
}

export function activitiesForBlock(block: TranscriptBlock): ActivityItem[] {
  if (block.content.kind === 'activities') return block.content.data
  const reasoning = block.content.data
  return [
    {
      id: `legacy-reasoning-${block.after_message}`,
      source_id: null,
      kind: 'reasoning',
      title: 'Reasoning',
      detail: null,
      arguments: null,
      output: null,
      image_urls: [],
      failed: false,
      complete: true,
      file_changes: [],
      display_target: null,
      display_description: null,
      reasoning,
    },
  ]
}

function asThreadGoal(payload: unknown): ThreadGoal | null {
  const value = asRecord(payload)
  if (!value || typeof value.objective !== 'string' || typeof value.status !== 'string') {
    return null
  }
  return value as unknown as ThreadGoal
}

function setTitleFromPrompt(session: AgentSession, prompt: string) {
  if (session.messages.length > 0 || session.title !== 'New task' || session.auto_title) return
  let title = prompt.split(/\s+/u).filter(Boolean).slice(0, 7).join(' ')
  if (!title) return
  if ([...title].length > 54) title = `${[...title].slice(0, 53).join('')}…`
  session.auto_title = title
}

function activeTurn(session: AgentSession) {
  const turn = session.turns.at(-1)
  return turn?.status === 'running' ? turn : undefined
}

function mutableActiveTurn(draft: SessionDraft): AgentTurn | undefined {
  const turn = activeTurn(draft.session)
  if (!turn) return undefined
  const index = draft.session.turns.length - 1
  if (draft.clonedTurns.has(index)) return turn
  const copy = { ...turn }
  draft.session.turns[index] = copy
  draft.clonedTurns.add(index)
  return copy
}

function acceptTurnOutput(draft: SessionDraft): boolean {
  const { session } = draft
  const turn = mutableActiveTurn(draft)
  if (!turn || !['connecting', 'working', 'waiting', 'background'].includes(session.status)) {
    return false
  }
  if (!turn.provider_turn_started) {
    turn.provider_turn_started = true
  }
  if (session.status === 'connecting') {
    session.status = 'working'
  }
  return true
}

function isActivityKind(value: unknown): value is ActivityKind {
  return (
    typeof value === 'string' &&
    [
      'reasoning',
      'command',
      'fileChange',
      'fileRead',
      'fileSearch',
      'fileList',
      'search',
      'plan',
      'tool',
    ].includes(value)
  )
}

function isPermissionOption(
  value: unknown,
): value is { id: string; label: string; allow: boolean } {
  const option = asRecord(value)
  return Boolean(
    option &&
      typeof option.id === 'string' &&
      typeof option.label === 'string' &&
      typeof option.allow === 'boolean',
  )
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null
}
