import type { AgentSession, MessageAttachment, TurnContext } from './generated'

export function turnContext(session: AgentSession, displayContent: string, attachments: MessageAttachment[]): TurnContext {
  return { expected: liveOptions(session), displayContent, attachments }
}

export function liveOptions(session: AgentSession): TurnContext['expected'] {
  return {
    mode: session.runtime_mode,
    model: session.model ?? null,
    reasoningEffort: session.reasoning_effort ?? null,
    serviceTier: session.service_tier ?? null,
    contextWindow: session.context_window ?? null,
  }
}

const liveFields = ['runtime_mode', 'model', 'reasoning_effort', 'service_tier', 'context_window'] as const

export function liveOptionsChanged(left: AgentSession, right: AgentSession): boolean {
  return liveFields.some((key) => (left[key] ?? null) !== (right[key] ?? null))
}

/** Apply an edit or its inverse to the latest projection. In-flight provider
 * events own the transcript, queue, cursor, pending controls and turn status. */
export function mergeSessionEdits(current: AgentSession, before: AgentSession, after: AgentSession): AgentSession {
  const edited = { ...current, updated_at: Math.max(current.updated_at, after.updated_at) }
  function copy<K extends keyof AgentSession>(key: K) {
    if (before[key] !== after[key]) edited[key] = after[key]
  }
  for (const key of liveFields) copy(key)
  for (const key of ['title', 'project_id', 'workspace', 'agent_preset', 'provider'] as const) copy(key)
  return edited
}

/** Serialize mutations per session, including the save that makes a change
 * visible to a new runtime. Other sessions can start immediately. */
export class SessionUpdates {
  private readonly pending = new Map<string, Promise<unknown>>()

  get busy(): boolean {
    return this.pending.size > 0
  }

  run<T>(id: string, operation: () => Promise<T>): Promise<T> {
    const previous = this.pending.get(id)
    const result = previous ? previous.then(operation, operation) : operation()
    this.pending.set(id, result)
    const clear = () => {
      if (this.pending.get(id) === result) this.pending.delete(id)
    }
    void result.then(clear, clear)
    return result
  }

  async ready(id: string): Promise<void> {
    while (this.pending.has(id)) await this.pending.get(id)
  }
}
