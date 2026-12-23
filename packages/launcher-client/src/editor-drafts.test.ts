import { expect, test } from 'bun:test'
import type { LauncherClient } from './client'
import { EditorDraftSync, supportsEditorDrafts } from './editor-drafts'
import type { WorkspaceOperation, WorkspaceResult } from './generated'

type Record = Extract<WorkspaceResult, { type: 'editorDraft' }>
type Put = Extract<WorkspaceOperation, { type: 'putEditorDraft' }>
const absent: Record = { type: 'editorDraft', revision: null, base_version: null, content: null }

function fixture(existing: Record = absent) {
  let stored = existing
  const puts: Put[] = []
  const socket = {
    generation: 4, connected: true, daemonInfo: { capabilities: ['editorDrafts'] },
    request: async ({ operation }: { operation: WorkspaceOperation }) => {
      if (operation.type === 'putEditorDraft') {
        puts.push(operation)
        if (operation.expected_revision !== stored.revision) throw new Error('stale draft')
        stored = operation.content === null ? absent : {
          type: 'editorDraft', revision: String(puts.length), content: operation.content, base_version: operation.base_version,
        }
      } else if (operation.type !== 'readEditorDraft') throw new Error('unexpected operation')
      return { type: 'workspace', result: stored }
    },
  }
  const client = socket as unknown as LauncherClient
  const editor = () => new EditorDraftSync(client, '/root', 'source.txt')
  return { editor, get: () => stored, puts, socket, client }
}

test('a host draft requires explicit restoration and retains its original disk version', async () => {
  const { editor, puts } = fixture({ type: 'editorDraft', content: '', base_version: 'v1', revision: 'remote' })
  const sync = editor()
  await sync.flush()
  expect(sync.getSnapshot().available?.content).toBe('')
  expect(puts).toHaveLength(0)
  expect(sync.restore()).toEqual({ content: '', baseVersion: 'v1', revision: 'remote' })
  sync.schedule('continued', 'v1')
  await sync.flush()
  expect(puts[0]?.expected_revision).toBe('remote')
  expect(puts[0]?.base_version).toBe('v1')
  await sync.saved('continued', 'v2')
  expect(puts[1]?.content).toBeNull()
  expect(puts[1]?.expected_revision).toBe('1')
})

test('edits during a save survive and the writer coalesces pending updates', async () => {
  const { editor, get, puts } = fixture()
  const sync = editor()
  sync.start()
  sync.schedule('a', 'disk')
  sync.schedule('ab', 'disk')
  await sync.flush()
  expect(puts).toHaveLength(1)
  const write = sync.saved('ab', 'saved')
  sync.schedule('abc', 'saved')
  await Promise.all([write, sync.flush()])
  expect(get().content).toBe('abc')
  expect(get().base_version).toBe('saved')
  sync.schedule('abcd', 'saved')
  await sync.saved('abc', 'newer')
  expect(get().content).toBe('abcd')
  expect(get().base_version).toBe('newer')
})

test('a second device cannot write or clear a concurrent draft', async () => {
  const { editor, get, puts } = fixture()
  const a = editor()
  const b = editor()
  await Promise.all([a.flush(), b.flush()])
  a.schedule('one', 'disk')
  await a.flush()
  b.schedule('two', 'disk')
  await b.flush()
  expect(b.getSnapshot().status).toBe('failed')
  expect(get().content).toBe('one')
  b.retry()
  await b.flush()
  expect(b.getSnapshot().available?.content).toBe('one')
  await b.saved('two', 'newer')
  expect(get().content).toBe('one')
  expect(puts).toHaveLength(2)
})

test('a stale clear fails without deleting another client’s revision', async () => {
  const { editor, get } = fixture()
  const a = editor()
  a.schedule('one', 'disk')
  await a.flush()
  const b = editor()
  await b.flush()
  b.restore()
  b.schedule('two', 'disk')
  await b.flush()
  await a.saved('one', 'updated')
  expect(get().content).toBe('two')
  expect(a.getSnapshot().status).toBe('failed')
})

test('a late read cannot overwrite a draft typed locally or authorize an unconfirmed replacement', async () => {
  const { editor, puts } = fixture({ type: 'editorDraft', content: 'remote', revision: 'r', base_version: 'disk' })
  const a = editor()
  a.start()
  a.schedule('local', 'disk')
  await a.flush()
  expect(puts).toHaveLength(0)
  expect(a.getSnapshot().available?.content).toBe('remote')
  expect(a.restore()).toBeUndefined()
  a.discardAvailable()
  await a.flush()
  expect(puts[0]?.expected_revision).toBe('r')
  expect(puts[0]?.content).toBe('local')
})

test('another host at the same address cannot receive pending edits', async () => {
  const { editor, socket, puts } = fixture()
  const a = editor()
  await a.flush()
  a.schedule('pending', 'disk')
  Object.assign(socket.daemonInfo, { instanceId: 'replacement' })
  await a.flush()
  expect(puts).toHaveLength(0)
  expect(a.getSnapshot().status).toBe('failed')
})

test('unsupported or replaced connections never receive a scheduled draft', async () => {
  const { editor, socket, client, puts } = fixture()
  const a = editor()
  await a.flush()
  a.schedule('pending', 'disk')
  socket.generation++
  await a.flush()
  expect(puts).toHaveLength(0)
  expect(a.getSnapshot().status).toBe('failed')
  socket.daemonInfo.capabilities = ['hostWorkspace']
  expect(supportsEditorDrafts(client)).toBe(false)
})
