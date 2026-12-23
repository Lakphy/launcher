import { expect, test } from 'bun:test'
import type { LauncherClient } from './client'
import type { Command, SequencedEvent } from './generated'
import {
  authorizeComputer, bindComputerDraft, computerAuthorized, observeComputerAccess, revokeComputerAccess,
  selectComputerTask, startComputerTask, watchComputer,
} from './computer-use'

function fixture() {
  const requests: Command[] = []
  let listener: ((event: SequencedEvent) => void) | undefined
  const socket = {
    generation: 1,
    connected: true,
    request: async (command: Command) => {
      requests.push(command)
      return { type: 'ack' }
    },
    subscribe: (_id: string, _runtime: string, next: typeof listener) => {
      listener = next
      return () => { listener = undefined }
    },
  }
  return { client: socket as unknown as LauncherClient, socket, requests, frame(sequence: number) {
    listener?.({ sessionId: 's', runtimeId: 'r', epoch: 'e', sequence,
      event: { kind: 'computerUseUpdated', payload: { visible: true, imageUrl: 'data:image/png;base64,QQ==' } } })
  } }
}

test('Computer Use opt-in belongs to one authorized task and connection', async () => {
  const { client, socket } = fixture()
  selectComputerTask(client, 'first')
  expect(startComputerTask(client, 'codex', 'first')).toBe(false)
  await authorizeComputer(client, ' invite ')
  selectComputerTask(client, 'first')
  expect(startComputerTask(client, 'codex', 'different')).toBe(false)
  expect(startComputerTask(client, 'claude', 'first')).toBe(false)
  expect(startComputerTask(client, 'codex', 'first')).toBe(true)
  expect(startComputerTask(client, 'codex', 'first')).toBe(false)
  selectComputerTask(client, 'new')
  socket.generation++
  expect(computerAuthorized(client)).toBe(false)
  expect(startComputerTask(client, 'codex', 'new')).toBe(false)
  const pending = authorizeComputer(client, 'expired')
  socket.generation++
  await expect(pending).rejects.toThrow('expired')
})

test('only transient Computer Use frames reach previews, and closing never stops a task', async () => {
  const f = fixture()
  await authorizeComputer(f.client, 'grant')
  const images: Array<string | undefined> = []
  const close = watchComputer(f.client, 's', 'r', url => images.push(url), () => {})
  f.frame(1)
  f.frame(0)
  close()
  f.frame(0)
  expect(images).toEqual(['data:image/png;base64,QQ=='])
  expect(f.requests.slice(1)).toEqual([
    { type: 'watchComputerUse', watching: true },
    { type: 'watchComputerUse', watching: false },
  ])
})

test('a new composer cannot authorize a concurrent task or clear another composer', async () => {
  const { client } = fixture()
  await authorizeComputer(client, 'invite')
  selectComputerTask(client, 'draft:one')
  selectComputerTask(client, 'draft:two')
  expect(startComputerTask(client, 'codex', 'unrelated')).toBe(false)
  bindComputerDraft(client, 'draft:one', 'created')
  selectComputerTask(client, 'draft:two', false)
  expect(startComputerTask(client, 'codex', 'created')).toBe(true)
  bindComputerDraft(client, 'draft:one', 'second')
  expect(startComputerTask(client, 'codex', 'second')).toBe(false)
})

test('viewers on one connection share the subscription until the last view closes', async () => {
  const f = fixture()
  await authorizeComputer(f.client, 'grant')
  const open = () => watchComputer(f.client, 's', 'r', () => {}, () => {})
  const first = open()
  const second = open()
  first()
  first()
  expect(f.requests.slice(1)).toEqual([{ type: 'watchComputerUse', watching: true }])
  second()
  expect(f.requests.at(-1)).toEqual({ type: 'watchComputerUse', watching: false })
})

test('revoking an invitation retires watching and delayed authorization replies', async () => {
  const f = fixture()
  await authorizeComputer(f.client, 'grant')
  const images: string[] = []
  const close = watchComputer(f.client, 's', 'r', url => { if (url) images.push(url) }, () => {})
  const pending = authorizeComputer(f.client, 'delayed')
  let granted = true
  const unsubscribe = observeComputerAccess(f.client, () => { granted = computerAuthorized(f.client) })
  revokeComputerAccess(f.client)
  f.frame(0)
  close()
  unsubscribe()
  await expect(pending).rejects.toThrow('expired')
  expect(granted).toBe(false)
  expect(images).toEqual([])
})
