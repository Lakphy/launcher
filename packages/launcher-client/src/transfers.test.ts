import { expect, test } from 'bun:test'
import { downloadEntries, uploadEntries } from './transfers'
import type { LauncherClient } from './client'
import type { TransferOperation, TransferResult } from './generated'

function fixture(fn: (arg: TransferOperation) => TransferResult) {
  return { request: async ({ operation }: {operation: TransferOperation}) => ({type: 'transfer', result: fn(operation)}) } as unknown as LauncherClient
}

test('multi-chunk bytes round trip exactly including zero length files and empty directories', async () => {
  const source = Uint8Array.from({length: 256 * 1024 + 3}, (_, index) => index % 256)
  const entries = [
    { components: [], isDir: true, size: 0 },
    { components: ['empty'], isDir: true, size: 0 },
    { components: ['none'], isDir: false, size: 0 },
    { components: ['data'], isDir: false, size: source.length },
  ]
  const chunks = new Map<number, string>()
  let download = false
  const client = fixture((operation) => {
    switch (operation.type) {
      case 'beginUpload':
      case 'beginDownload':
        download = operation.type === 'beginDownload'
        return { type: 'ready', id: '1', entries, name: 'project' }
      case 'writeChunk':
        chunks.set(operation.offset, operation.data)
        return { type: 'progress', offset: operation.offset + atob(operation.data).length, total: source.length }
      case 'readChunk':
        return { type: 'chunk', offset: operation.offset, data: chunks.get(operation.offset)! }
      case 'finish':
        return download ? { type: 'done' } : { type: 'resolved', path: '/host/project', reference: 'id', name: 'project', isDir: true }
      default: throw new Error(operation.type)
    }
  })
  const item = await uploadEntries(client, 'project', entries.map((item) => ({
    ...item, read: async (from, count) => source.slice(from, from + count),
  })))
  expect(chunks.size).toBe(2)
  const result = await downloadEntries(client, item.path)
  expect(result.files[3]!.bytes).toEqual(source)
  expect(result.files[1]!.isDir).toBe(true)
})

test('bad acknowledgment cancels the transfer and never calls finish', async () => {
  const calls: string[] = []
  const client = fixture((operation) => {
    calls.push(operation.type)
    if (operation.type === 'beginUpload') return { type: 'ready', id: '1', entries: operation.entries, name: 'x' }
    if (operation.type === 'writeChunk') return { type: 'progress', offset: 0, total: 1 }
    return { type: 'done' }
  })
  await expect(uploadEntries(client, 'x', [{ components: [], size: 1, isDir: false, read: async () => new Uint8Array(1) }])).rejects.toThrow('acknowledgement')
  expect(calls).toEqual(['beginUpload', 'writeChunk', 'cancel'])
})

for (const direction of ['upload', 'download']) {
  test(`${direction} cancellation before starting or after the final chunk never commits`, async () => {
    const calls: string[] = []
    const entries = [{ components: [], size: 1, isDir: false, read: async () => new Uint8Array(1) }]
    const client = fixture((operation) => {
      calls.push(operation.type)
      switch (operation.type) {
        case 'beginUpload':
        case 'beginDownload': return { type: 'ready', id: '1', entries, name: 'x' }
        case 'writeChunk': return { type: 'progress', offset: 1, total: 1 }
        case 'readChunk': return { type: 'chunk', offset: 0, data: 'AA==' }
        default: return { type: 'done' }
      }
    })
    const controller = new AbortController()
    const options = { signal: controller.signal, progress: () => controller.abort() }
    const run = () => direction === 'upload'
      ? uploadEntries(client, 'x', entries, options)
      : downloadEntries(client, '/x', options)
    await expect(run()).rejects.toThrow('cancelled')
    await expect(run()).rejects.toThrow('cancelled')
    expect(calls).toEqual(direction === 'upload'
      ? ['beginUpload', 'writeChunk', 'cancel']
      : ['beginDownload', 'readChunk', 'cancel'])
  })
}

test('a reconnect during a device read does not resume a chunk or send cancellation to the new lane', async () => {
  const calls: string[] = []
  let generation = 1
  const client = fixture((operation) => {
    calls.push(operation.type)
    if (operation.type !== 'beginUpload') throw new Error('unexpected command')
    return { type: 'ready', id: '1', name: operation.name, entries: operation.entries }
  })
  Object.defineProperty(client, 'generation', { get: () => generation })
  await expect(uploadEntries(client, 'file', [{
    components: [], isDir: false, size: 1,
    read: async () => { generation++; return Uint8Array.of(1) },
  }])).rejects.toThrow('Connection changed')
  expect(calls).toEqual(['beginUpload'])
})

test('cancelling stalled reads frees all four slots and ignores late I/O errors', async () => {
  const controller = new AbortController()
  const pending = Promise.withResolvers<Uint8Array>()
  const full = Promise.withResolvers<void>()
  const cancelled: string[] = []
  let started = 0
  const client = fixture((op) => {
    if (op.type === 'beginUpload') return { type: 'ready', name: op.name, id: op.name, entries: op.entries }
    if (op.type === 'cancel') { cancelled.push(op.id); return { type: 'done' } }
    if (op.type === 'finish') return { type: 'resolved', name: op.id, path: '/' + op.id, isDir: false, reference: null }
    throw new Error('unexpected late chunk')
  })
  const uploads = Array.from({ length: 4 }, (_, i) => uploadEntries(client, String(i), [{
    components: [], isDir: false, size: 1,
    read: () => { if (++started === 4) full.resolve(); return pending.promise },
  }], { signal: controller.signal }))
  const queued = uploadEntries(client, 'next', [{ components: [], isDir: false, size: 0 }])
  await full.promise
  controller.abort()
  const failures = await Promise.allSettled(uploads)
  expect(failures.every(f => f.status === 'rejected' && /cancelled/.test(String(f.reason)))).toBe(true)
  expect(cancelled.sort()).toEqual(['0', '1', '2', '3'])
  expect((await queued).path).toBe('/next')
  pending.reject(new Error('late provider error'))
})

test('malformed or colliding downloads are rejected before a device can receive any file', async () => {
  for (const paths of [[['missing', 'x']], [['a'], ['A']], [['é'], ['e\u0301']], [['x.']], [['..']], [['COM¹.txt']]]) {
    const calls: string[] = []
    const client = fixture((operation) => {
      calls.push(operation.type)
      if (operation.type !== 'beginDownload') return { type: 'done' }
      return { type: 'ready', id: '1', name: 'root', entries: [
        { components: [], isDir: true, size: 0 },
        ...paths.map((components) => ({ components, isDir: false, size: 1 })),
      ] }
    })
    await expect(downloadEntries(client, '/folder')).rejects.toThrow()
    expect(calls).toEqual(['beginDownload', 'cancel'])
  }
})

test('bulk uploads and downloads share a bounded pool until finish or cancellation', async () => {
  const active = new Set<string>()
  let peak = 0
  let next = 0
  const entries = [{ components: [], isDir: false, size: 0 }]
  const client = fixture((operation) => {
    if (operation.type === 'beginUpload' || operation.type === 'beginDownload') {
      const id = (operation.type === 'beginUpload' ? 'u' : 'd') + next++
      active.add(id)
      peak = Math.max(peak, active.size)
      return { type: 'ready', id, name: 'item', entries }
    }
    if (operation.type !== 'finish' || !active.delete(operation.id)) throw new Error('unexpected command')
    return operation.id.startsWith('u')
      ? { type: 'resolved', name: 'item', path: '/item', isDir: false, reference: null }
      : { type: 'done' }
  })
  await Promise.all(Array.from({ length: 22 }, (_, i) => i % 2
    ? uploadEntries(client, 'item', entries) : downloadEntries(client, '/item')))
  expect(next).toBe(22)
  expect(peak).toBe(4)
  expect(active.size).toBe(0)
})

test('queued files never open after cancellation or a change of connection', async () => {
  let generation = 0
  let opened = 0
  const client = fixture(() => { throw new Error('unexpected RPC') })
  Object.defineProperty(client, 'generation', { get: () => generation })
  const load = async () => {
    opened++
    return [{ components: [], isDir: false, size: 0 }]
  }
  const controller = new AbortController()
  const tasks = Array.from({ length: 6 }, (_, i) => uploadEntries(client, 'file', load,
    i === 4 ? { signal: controller.signal } : {}))
  const results = Promise.allSettled(tasks)
  controller.abort()
  generation++
  const errors = (await results).map((item) => item.status === 'rejected' ? String(item.reason) : '')
  expect(errors[4]).toContain('cancelled')
  expect(errors[5]).toContain('Connection changed')
  expect(opened).toBe(4)
})
