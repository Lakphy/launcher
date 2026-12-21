import type { BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind, BackgroundWorkStatus, SequencedEvent } from './generated'
export type { BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind, BackgroundWorkStatus } from './generated'

export type BackgroundWorkEvent =
  | { type: 'upsert'; item: BackgroundWorkItem }
  | { type: 'outputDelta'; key: BackgroundWorkKey; delta: string }
  | { type: 'reconcileProcesses'; items: BackgroundWorkItem[] }
  | { type: 'reconcileLive'; items: BackgroundWorkItem[] }
  | { type: 'stopRequested'; key: BackgroundWorkKey; controlId?: string }
  | { type: 'stopFailed'; key: BackgroundWorkKey; controlId?: string; message: string }

export type BackgroundWorkUpdate = BackgroundWorkEvent
  | { type: 'settleForeground'; success: boolean; includeSubagents: boolean }

const MAX_BACKGROUND_OUTPUT_CHARS = 512 * 1024
const MAX_SETTLED_BACKGROUND_ITEMS = 24

type WorkCursor = Omit<SequencedEvent, 'event'>

// One per subscription. A query refetch can advance the transcript cursor
// while live work is still buffered. The transcript never contains these
// items, so only a work snapshot or a previously consumed frame covers them.
export function createBackgroundWorkReplay(sessionId: string, runtimeId: string, subagentsOnly = false) {
  let snapshot: WorkCursor | undefined
  let applied: WorkCursor | undefined
  return {
    restore(events: readonly SequencedEvent[]): BackgroundWorkItem[] | null {
      const { items, cursor } = decodeSubagentSnapshot(sessionId, runtimeId, events)
      if (events.length && !cursor) return null
      if (cursor && [snapshot, applied].some((seen) =>
        seen?.epoch === cursor.epoch && seen.sequence > cursor.sequence,
      )) return null
      snapshot = cursor
      return items
    },
    read(event: SequencedEvent): BackgroundWorkUpdate | null {
      const { kind, payload } = event.event
      if (kind !== 'backgroundWork' && kind !== 'turnFinished' && kind !== 'turnParked') return null
      if (event.sessionId !== sessionId || event.runtimeId !== runtimeId || covers(applied, event)) return null
      applied = { sessionId, runtimeId, epoch: event.epoch, sequence: event.sequence }
      if (kind !== 'backgroundWork') {
        const includeSubagents = !covers(snapshot, event)
        if (subagentsOnly && !includeSubagents) return null
        return { type: 'settleForeground', success: asObject(payload)?.success !== false, includeSubagents }
      }
      const work = liveBackgroundWorkEvent(event, snapshot)
      if (!work || !subagentsOnly) return work
      // Mobile only displays children. Never retain process output there.
      if (work.type === 'reconcileProcesses') return null
      if (work.type === 'reconcileLive') {
        return { ...work, items: work.items.filter((item) => item.key.kind === 'subagent') }
      }
      return (work.type === 'upsert' ? work.item.key : work.key).kind === 'subagent' ? work : null
    },
  }
}

// Attach is a point-in-time view of child work, independent of the
// transcript. It may be ahead of hydration, even in the middle of a turn.
export function decodeSubagentSnapshot(
  sessionId: string,
  runtimeId: string,
  events: readonly SequencedEvent[],
) {
  const items: BackgroundWorkItem[] = []
  let cursor: WorkCursor | undefined
  for (const { event, ...position } of events) {
    if (position.sessionId !== sessionId || position.runtimeId !== runtimeId
      || event.kind !== 'backgroundWork') continue
    const decoded = decodeBackgroundWorkEvent(event.payload)
    if (decoded?.type !== 'upsert' || decoded.item.key.kind !== 'subagent') continue
    cursor ??= position
    items.push(decoded.item)
  }
  return { cursor, items }
}

export function restoreSubagents(
  current: BackgroundWorkItem[],
  items: BackgroundWorkItem[],
): BackgroundWorkItem[] {
  const restored = new Map(items.map((item) => [item.key.providerId, item]))
  // A fresh snapshot also resolves stale local stop requests. Leave
  // process/monitor state and any retained settled history intact.
  let next = current.flatMap((item): BackgroundWorkItem[] => {
    if (item.key.kind !== 'subagent') return [item]
    const snapshot = restored.get(item.key.providerId)
    if (snapshot) {
      // The daemon's attach budget can be smaller than the local log.
      if (snapshot.outputTruncated && snapshot.output && item.output?.endsWith(snapshot.output)) {
        restored.set(item.key.providerId, {
          ...snapshot, output: item.output, outputTruncated: item.outputTruncated,
        })
      }
      return []
    }
    return isLiveBackgroundStatus(item.status)
      ? [{ ...item, status: 'lost', canStop: false, controlId: null, updatedAtMs: Date.now() }]
      : [item]
  })
  for (const item of restored.values()) next = upsertBackgroundItem(next, item)
  return trimSettledBackgroundItems(next)
}

function covers(cursor: WorkCursor | undefined, event: SequencedEvent) {
  return cursor !== undefined && cursor.sessionId === event.sessionId && cursor.runtimeId === event.runtimeId
    && cursor.epoch === event.epoch && event.sequence <= cursor.sequence
}

export function liveBackgroundWorkEvent(
  event: SequencedEvent,
  cursor?: WorkCursor,
): BackgroundWorkEvent | null {
  if (event.event.kind !== 'backgroundWork') return null
  const work = decodeBackgroundWorkEvent(event.event.payload)
  if (!work || !covers(cursor, event)) return work
  if (work.type === 'reconcileLive' || work.type === 'reconcileProcesses') {
    return { type: 'reconcileProcesses', items: work.items.filter((item) => item.key.kind !== 'subagent') }
  }
  return (work.type === 'upsert' ? work.item.key : work.key).kind === 'subagent' ? null : work
}

export function decodeBackgroundWorkEvent(payload: unknown): BackgroundWorkEvent | null {
  const value = asObject(payload)
  if (!value || typeof value.type !== 'string') return null
  if (value.type === 'outputDelta') {
    const key = backgroundKey(value.key)
    return key && typeof value.delta === 'string'
      ? { type: 'outputDelta', key, delta: value.delta }
      : null
  }
  if (value.type === 'stopFailed') {
    const key = backgroundKey(value.key)
    if (!key || typeof value.message !== 'string') return null
    if (value.controlId != null && typeof value.controlId !== 'string') return null
    return { type: 'stopFailed', key, message: value.message, controlId: value.controlId ?? undefined }
  }
  if (value.type === 'upsert') {
    const item = backgroundItem(value.item ?? value.data ?? value['0'] ?? value)
    return item ? { type: 'upsert', item } : null
  }
  if (value.type === 'reconcileProcesses' || value.type === 'reconcileLive') {
    const rawItems = value.items ?? value.data ?? value['0']
    const items = Array.isArray(rawItems)
      ? rawItems.map(backgroundItem).filter((item): item is BackgroundWorkItem => Boolean(item))
      : []
    return { type: value.type, items }
  }
  if (value.type === 'stopRequested') {
    const key = backgroundKey(value.key ?? value.data ?? value['0'] ?? value)
    return key ? { type: 'stopRequested', key } : null
  }
  return null
}

export function reduceBackgroundWork(
  current: BackgroundWorkItem[],
  event: BackgroundWorkUpdate,
): BackgroundWorkItem[] {
  if (event.type === 'settleForeground') {
    return settleForegroundWork(current, event.success, event.includeSubagents)
  }
  let next = current
  if (event.type === 'upsert') {
    next = upsertBackgroundItem(next, event.item)
  } else if (event.type === 'outputDelta') {
    return current.map((item) => {
      if (!sameBackgroundKey(item.key, event.key)) return item
      const output = (item.output ?? '') + event.delta
      return {
        ...item,
        output: boundBackgroundOutput(output),
        outputTruncated: item.outputTruncated || output.length > MAX_BACKGROUND_OUTPUT_CHARS,
        updatedAtMs: Date.now(),
      }
    })
  } else if (event.type === 'reconcileProcesses') {
    next = reconcileBackgroundItems(next, event.items, false)
  } else if (event.type === 'reconcileLive') {
    next = reconcileBackgroundItems(next, event.items, true)
  } else if (event.type === 'stopRequested') {
    next = next.map((item) => matchesStopTarget(item, event) && canStopBackgroundWork(item)
      ? { ...item, status: 'stopping', updatedAtMs: Date.now() }
      : item)
  } else {
    next = next.map((item) => {
      if (!matchesStopTarget(item, event) || !isLiveBackgroundStatus(item.status)) {
        return item
      }
      return {
        ...item,
        detail: event.message,
        status: item.key.kind === 'monitor' ? 'monitoring' : 'running',
        updatedAtMs: Date.now(),
      }
    })
  }
  return trimSettledBackgroundItems(next)
}

// Legacy daemon events identify work by key. A stop can fail after a
// child starts another turn with a different stop handle.
function matchesStopTarget(item: BackgroundWorkItem, event: { key: BackgroundWorkKey; controlId?: string }) {
  return sameBackgroundKey(item.key, event.key)
    && (event.controlId === undefined || item.controlId === event.controlId)
}

function upsertBackgroundItem(
  current: BackgroundWorkItem[],
  incoming: BackgroundWorkItem,
): BackgroundWorkItem[] {
  const index = current.findIndex((item) => sameBackgroundKey(item.key, incoming.key))
  const existing = index >= 0 ? current[index] : undefined
  if (
    incoming.key.kind !== 'subagent'
    && !incoming.background
    && !existing?.background
    && !isLiveBackgroundStatus(incoming.status)
  ) {
    return existing ? current.filter((_, itemIndex) => itemIndex !== index) : current
  }
  const output = incoming.output == null
    ? existing?.output ?? null
    : boundBackgroundOutput(incoming.output)
  const merged: BackgroundWorkItem = existing
    ? {
        ...existing,
        ...incoming,
        title: incoming.title || existing.title,
        detail: incoming.detail ?? existing.detail,
        command: incoming.command ?? existing.command,
        cwd: incoming.cwd ?? existing.cwd,
        output,
        outputTruncated: incoming.output == null
          ? existing.outputTruncated
          : incoming.outputTruncated || incoming.output.length > MAX_BACKGROUND_OUTPUT_CHARS,
        startedAtMs: Math.min(existing.startedAtMs, incoming.startedAtMs),
        updatedAtMs: Math.max(existing.updatedAtMs, incoming.updatedAtMs),
        durationMs: incoming.durationMs ?? existing.durationMs,
        exitCode: incoming.exitCode ?? existing.exitCode,
        background: existing.background || incoming.background,
        canStop: isLiveBackgroundStatus(incoming.status) && (incoming.key.kind === 'subagent'
          ? incoming.canStop
          : existing.canStop || incoming.canStop),
        controlId: incoming.key.kind === 'subagent'
          ? incoming.controlId
          : incoming.controlId ?? existing.controlId,
        originActivityId: incoming.originActivityId ?? existing.originActivityId,
        role: incoming.role ?? existing.role,
        model: incoming.model ?? existing.model,
        parentId: incoming.parentId ?? existing.parentId,
        status: existing.status === 'stopping' && isStoppableBackgroundStatus(incoming.status)
          && (incoming.key.kind !== 'subagent' || existing.controlId === incoming.controlId)
          ? 'stopping'
          : incoming.status,
      }
    : {
        ...incoming,
        output,
        outputTruncated: incoming.outputTruncated
          || (incoming.output?.length ?? 0) > MAX_BACKGROUND_OUTPUT_CHARS,
      }
  if (index < 0) return [...current, merged]
  const next = [...current]
  next[index] = merged
  return next
}

function reconcileBackgroundItems(
  current: BackgroundWorkItem[],
  incoming: BackgroundWorkItem[],
  allKinds: boolean,
): BackgroundWorkItem[] {
  const present = new Set(incoming.map((item) => backgroundKeyId(item.key)))
  let next = current.map((item) => {
    const includedKind = allKinds || item.key.kind !== 'subagent'
    if (
      includedKind
      && (item.background || item.key.kind === 'subagent')
      && isLiveBackgroundStatus(item.status)
      && !present.has(backgroundKeyId(item.key))
    ) {
      return { ...item, status: 'lost' as const, canStop: false, updatedAtMs: Date.now() }
    }
    return item
  })
  for (const item of incoming) next = upsertBackgroundItem(next, item)
  return next
}

export function markBackgroundWorkLost(current: BackgroundWorkItem[]): BackgroundWorkItem[] {
  return trimSettledBackgroundItems(current.map((item) => isLiveBackgroundStatus(item.status)
    ? { ...item, status: 'lost', canStop: false, controlId: null, updatedAtMs: Date.now() }
    : item))
}

export function settleForegroundWork(
  current: BackgroundWorkItem[],
  success: boolean,
  includeSubagents = true,
): BackgroundWorkItem[] {
  return trimSettledBackgroundItems(current.flatMap((item): BackgroundWorkItem[] => {
    if (item.background || !isLiveBackgroundStatus(item.status)) return [item]
    if (item.key.kind !== 'subagent') return []
    if (!includeSubagents) return [item]
    return [{
      ...item, status: success ? 'completed' : 'failed',
      canStop: false, controlId: null, updatedAtMs: Date.now(),
    }]
  }))
}

export function canStopBackgroundWork(
  item: BackgroundWorkItem,
): item is BackgroundWorkItem & { controlId: string } {
  return isStoppableBackgroundStatus(item.status) && item.canStop === true
    && typeof item.controlId === 'string' && item.controlId.trim().length > 0
}

function trimSettledBackgroundItems(items: BackgroundWorkItem[]): BackgroundWorkItem[] {
  if (items.length <= MAX_SETTLED_BACKGROUND_ITEMS) return items
  const settled = items.filter((item) => !isLiveBackgroundStatus(item.status))
  if (settled.length <= MAX_SETTLED_BACKGROUND_ITEMS) return items
  const remove = new Set(
    settled
      .sort((a, b) => a.updatedAtMs - b.updatedAtMs)
      .slice(0, settled.length - MAX_SETTLED_BACKGROUND_ITEMS)
      .map((item) => backgroundKeyId(item.key)),
  )
  return items.filter((item) => !remove.has(backgroundKeyId(item.key)))
}

function backgroundItem(value: unknown): BackgroundWorkItem | null {
  const item = asObject(value)
  const key = backgroundKey(item?.key)
  if (
    !item
    || !key
    || typeof item.title !== 'string'
    || !isBackgroundStatus(item.status)
  ) return null
  return item as unknown as BackgroundWorkItem
}

function backgroundKey(value: unknown): BackgroundWorkKey | null {
  const key = asObject(value)
  if (!key || !isBackgroundKind(key.kind) || typeof key.providerId !== 'string') return null
  return { kind: key.kind, providerId: key.providerId }
}

function asObject(value: unknown): Record<string, unknown> | null {
  return value != null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null
}

export function backgroundKeyId(key: BackgroundWorkKey) {
  return `${key.kind}:${key.providerId}`
}

function sameBackgroundKey(left: BackgroundWorkKey, right: BackgroundWorkKey) {
  return left.kind === right.kind && left.providerId === right.providerId
}

function isBackgroundKind(value: unknown): value is BackgroundWorkKind {
  return value === 'process' || value === 'monitor' || value === 'subagent'
}

function isBackgroundStatus(value: unknown): value is BackgroundWorkStatus {
  return [
    'starting',
    'running',
    'monitoring',
    'stopping',
    'completed',
    'failed',
    'stopped',
    'lost',
  ].includes(String(value))
}

export function isLiveBackgroundStatus(status: BackgroundWorkStatus) {
  return status === 'starting'
    || status === 'running'
    || status === 'monitoring'
    || status === 'stopping'
}

function isStoppableBackgroundStatus(status: BackgroundWorkStatus) {
  return status === 'starting' || status === 'running' || status === 'monitoring'
}

function boundBackgroundOutput(output: string) {
  if (output.length <= MAX_BACKGROUND_OUTPUT_CHARS) return output
  const start = output.length - MAX_BACKGROUND_OUTPUT_CHARS
  const first = output.charCodeAt(start)
  return output.slice(first >= 0xdc00 && first <= 0xdfff ? start + 1 : start)
}
