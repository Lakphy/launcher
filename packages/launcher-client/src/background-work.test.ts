import { expect, test } from 'bun:test'
import {
  canStopBackgroundWork,
  createBackgroundWorkReplay,
  decodeBackgroundWorkEvent,
  decodeSubagentSnapshot,
  liveBackgroundWorkEvent,
  markBackgroundWorkLost,
  reduceBackgroundWork,
  restoreSubagents,
  settleForegroundWork,
  type BackgroundWorkItem,
} from './background-work'
import type { SequencedEvent } from './generated'

function agent(providerId: string): BackgroundWorkItem {
  return {
    key: { kind: 'subagent', providerId }, title: providerId, status: 'running',
    role: 'reviewer', model: null, parentId: 'main', originActivityId: 'call',
    command: 'Review this change', cwd: null, detail: null, exitCode: null,
    startedAtMs: 10, updatedAtMs: 20, durationMs: null,
    output: null, outputTruncated: false, background: true,
    canStop: true, controlId: providerId,
  }
}

test('one tool starts independent agents and their output survives the main turn', () => {
  const first = agent('one')
  const second = agent('two')
  const started = reduceBackgroundWork([], decodeBackgroundWorkEvent({ type: 'upsert', ...first })!)
  const items = reduceBackgroundWork(started, { type: 'upsert', item: second })
  const updated = reduceBackgroundWork(items, { type: 'outputDelta', key: second.key, delta: 'private work' })
  expect(updated[0]).toBe(items[0])
  expect(items[1]?.output).toBeNull()
  const settled = settleForegroundWork([...updated, { ...agent('three'), background: false }], true)
  expect(settled.map((item) => item.status)).toEqual(['running', 'running', 'completed'])
  expect(settled[1]?.output).toBe('private work')
  expect(reduceBackgroundWork(settled, { type: 'reconcileProcesses', items: [] })).toEqual(settled)
})

test('snapshots overwrite stale output, restore metadata, and revoke a previous stop handle', () => {
  const item = agent('one')
  const lost = markBackgroundWorkLost([{ ...item, output: 'partial' }])
  expect(lost[0]?.status).toBe('lost')
  const restored = reduceBackgroundWork(lost, {
    type: 'upsert', item: { ...item, title: '', command: null, output: 'partial + remainder' },
  })[0]!
  expect(restored).toMatchObject({ title: 'one', command: item.command, output: 'partial + remainder' })
  expect(canStopBackgroundWork(restored)).toBe(true)
  expect(canStopBackgroundWork({ ...restored, controlId: ' ' })).toBe(false)
  const revoked = reduceBackgroundWork([restored], {
    type: 'upsert', item: { ...item, canStop: false, controlId: null },
  })[0]!
  expect(revoked.controlId).toBeNull()
  expect(canStopBackgroundWork(revoked)).toBe(false)
  expect(revoked.output).toBe('partial + remainder')
})

test('stop failures cannot reopen a completed agent or change another agent', () => {
  const item = agent('one')
  const stopping = reduceBackgroundWork([item, agent('two')], { type: 'stopRequested', key: item.key })
  expect(canStopBackgroundWork(stopping[0]!)).toBe(false)
  expect(reduceBackgroundWork(stopping, { type: 'upsert', item })[0]?.status).toBe('stopping')
  const renewed = reduceBackgroundWork(stopping, { type: 'upsert', item: { ...item, controlId: 'next' } })
  expect(renewed[0]?.status).toBe('running')
  expect(canStopBackgroundWork(renewed[0]!)).toBe(true)
  const done = reduceBackgroundWork(stopping, {
    type: 'upsert', item: { ...item, status: 'completed', output: 'all done' },
  })
  expect(reduceBackgroundWork(done, {
    type: 'stopFailed', key: item.key, message: 'late',
  })).toEqual(done)
})

test('an old stop request or failure cannot affect a newer turn of the same child', () => {
  const first = agent('child')
  const { key } = first
  const oldStop = { type: 'stopRequested' as const, key, controlId: 'child' }
  const stopping = reduceBackgroundWork([first], oldStop)
  const next = reduceBackgroundWork(stopping, {
    type: 'upsert', item: { ...first, controlId: 'next', detail: 'new work' },
  })
  expect(reduceBackgroundWork(next, oldStop)).toEqual(next)
  const pending = reduceBackgroundWork(next, { ...oldStop, controlId: 'next' })
  expect(pending[0]?.status).toBe('stopping')
  const failure = { type: 'stopFailed' as const, key, controlId: 'child', message: 'timeout' }
  expect(reduceBackgroundWork(pending, failure)).toEqual(pending)
  expect(reduceBackgroundWork(pending, decodeBackgroundWorkEvent(failure)!)).toEqual(pending)
  for (const controlId of ['next', null, undefined]) {
    const event = decodeBackgroundWorkEvent({ ...failure, controlId })!
    expect(reduceBackgroundWork(pending, event)[0]).toMatchObject({ status: 'running', detail: 'timeout' })
  }
  expect(decodeBackgroundWorkEvent({ ...failure, controlId: 123 })).toBeNull()
})

test('many parallel children keep live work and the most recent results regardless of start order', () => {
  const first = agent('slow')
  const parallel = [first, agent('active'), ...Array.from({ length: 24 }, (_, index) => ({
    ...agent(String(index)), status: 'completed' as const, updatedAtMs: 20 + index,
  }))]
  const items = reduceBackgroundWork(parallel, {
    type: 'upsert', item: { ...first, status: 'completed', updatedAtMs: 60, output: 'last result' },
  })
  expect(items).toHaveLength(25)
  expect(items[0]?.output).toBe('last result')
  expect(items[1]?.status).toBe('running')
  expect(items[2]?.title).toBe('1')
})

test('mobile work replay accepts legacy streams, ignores unrelated logs, and deduplicates lifecycle events', () => {
  const mobile = createBackgroundWorkReplay('s', 'r', true)
  const wire = (sequence: number, payload: SequencedEvent['event']['payload'], kind = 'backgroundWork'): SequencedEvent => ({
    sessionId: 's', runtimeId: 'r', epoch: 'epoch', sequence, event: { kind, payload },
  })
  const key = { kind: 'subagent', providerId: 'child' }
  const spawn = wire(1, { type: 'upsert', key, title: 'Child', status: 'running', background: false })
  const delta = wire(3, { type: 'outputDelta', key, delta: 'done' })
  const finish = wire(4, { success: true }, 'turnFinished')
  let items = reduceBackgroundWork([], mobile.read(spawn)!)
  expect(mobile.read(wire(2, {
    type: 'outputDelta', key: { kind: 'process', providerId: 'shell' }, delta: 'shell',
  }))).toBeNull()
  items = reduceBackgroundWork(items, mobile.read(delta)!)
  items = reduceBackgroundWork(items, mobile.read(finish)!)
  expect(items[0]).toMatchObject({ output: 'done', status: 'completed' })
  expect(mobile.read(delta)).toBeNull()
  expect(mobile.read(finish)).toBeNull()
  expect(mobile.restore([spawn])).toBeNull()
  const next = { ...spawn, sequence: 9 }
  items = restoreSubagents(items, mobile.restore([next])!)
  expect(mobile.read({ ...finish, sequence: 8 })).toBeNull()
  expect(mobile.read({ ...delta, sequence: 9 })).toBeNull()
  expect(mobile.read({ ...delta, sequence: 10, runtimeId: 'other' })).toBeNull()
  items = reduceBackgroundWork(items, mobile.read({ ...delta, sequence: 10 })!)
  expect(items[0]).toMatchObject({ output: 'done', status: 'running' })
})

test('attach restores all agents at one sequence without applying older child deltas twice', () => {
  const wire = (payload: SequencedEvent['event']['payload']): SequencedEvent => ({
    sessionId: 's', runtimeId: 'r', epoch: 'epoch', sequence: 10,
    event: { kind: 'backgroundWork', payload },
  })
  const upsert = (id: string) => wire({
    type: 'upsert', key: { kind: 'subagent', providerId: id }, title: id, status: 'running',
    output: 'tail', outputTruncated: true, canStop: false, controlId: null,
  })
  const { cursor, items } = decodeSubagentSnapshot('s', 'r', [
    upsert('one'), upsert('two'), { ...upsert('other'), runtimeId: 'old' },
  ])
  const current = [
    { ...agent('one'), output: 'complete tail', status: 'stopping' as const },
    agent('missing'),
    { ...agent('p'), key: { kind: 'process' as const, providerId: 'p' } },
  ]
  const restored = restoreSubagents(current, items)
  expect(restored.map((item) => item.key.providerId)).toEqual(['missing', 'p', 'one', 'two'])
  expect(restored[0]?.status).toBe('lost')
  expect(restored[1]).toBe(current[2])
  expect(restored[2]).toMatchObject({ status: 'running', output: 'complete tail', outputTruncated: false })
  const delta = wire({ type: 'outputDelta', key: { kind: 'subagent', providerId: 'two' }, delta: 'tail' })
  expect(liveBackgroundWorkEvent(upsert('two'), cursor)).toBeNull()
  expect(liveBackgroundWorkEvent({ ...delta, sequence: 9 }, cursor)).toBeNull()
  expect(liveBackgroundWorkEvent(delta, cursor)).toBeNull()
  expect(liveBackgroundWorkEvent({ ...delta, sequence: 11 }, cursor)?.type).toBe('outputDelta')
  expect(liveBackgroundWorkEvent({ ...delta, epoch: 'next' }, cursor)?.type).toBe('outputDelta')
  expect(liveBackgroundWorkEvent({ ...delta, runtimeId: 'new' }, cursor)?.type).toBe('outputDelta')
  const process = wire({ type: 'outputDelta', key: { kind: 'process', providerId: 'p' }, delta: 'out' })
  expect(liveBackgroundWorkEvent(process, cursor)?.type).toBe('outputDelta')
})
