import { describe, expect, test } from 'vitest'
import { QueryClient } from '@tanstack/react-query'
import { pendingPath, LauncherRpcError, type Command, type ComposerDrafts, type LauncherClient } from '@launcher/client'
import {
  composerDraftFor,
  ComposerDraftWriter,
  mergeDeferredDraft,
  moveComposerDraftToEmpty,
  publishSavedDraft,
  queueDraftWrite,
  releaseSavedDraft,
  setComposerDraft,
} from './composer-drafts'

const draft = (text: string) => ({
  text, attachments: [{ path: text, mention: text, name: text, is_image: false, is_dir: false }],
})

function peer(responses: (string | Error | ComposerDrafts)[], guarded = true) {
  const commands: Command[] = []
  const client = {
    daemonInfo: { capabilities: guarded ? ['conditionalDrafts'] : [] },
    async request(command: Command) {
      commands.push(command)
      const response = responses.shift()
      if (response instanceof Error) throw response
      if (typeof response === 'object') return { type: 'composerDrafts', drafts: response }
      return { type: response }
    },
  } as unknown as LauncherClient
  return { client, commands }
}

const target = { type: 'session', sessionId: 'task' } as const
const empty = { text: '', attachments: [] }

describe('composer drafts', () => {
  test('deleting an in-flight upload prevents late completion from changing the current draft', () => {
    const selected = { text: '🙂abc', attachments: [] }
    const local = { 'session:task': selected }
    const pending = mergeDeferredDraft(local, {}, target, { text: '', attachments: [pendingPath('pending')] },
      { type: 'insertPaths', start: 2, end: 3 })
    expect(pending.text).toBe('🙂\uFFFCbc')
    const resolved = mergeDeferredDraft({ 'session:task': pending }, {}, target,
      draft('/host/文 件'), { type: 'resolvePath', id: 'pending' })
    expect(resolved.text).toBe('🙂/host/文 件bc')
    expect(resolved.attachments[0]?.tag?.start).toBe(2)
    expect(mergeDeferredDraft(local, {}, target, draft('/host/文 件'),
      { type: 'resolvePath', id: 'pending' })).toEqual(selected)
  })

  test('a saved text projection does not consume an ongoing transfer and old placeholders are not restored', async () => {
    const pending = { text: '\uFFFC🙂', attachments: [pendingPath('in-progress')] }
    const saved = { text: '🙂', attachments: [] }
    expect(composerDraftFor({ sessions: { task: pending } }, target)).toEqual(saved)
    const writer = new ComposerDraftWriter(target)
    const { client, commands } = peer(['ack', 'ack'])
    expect(await writer.save(client, pending)).toBe('saved')
    const next = mergeDeferredDraft({ 'session:task': pending }, {}, target, draft('/host/ok'),
      { type: 'resolvePath', id: 'in-progress' })
    expect(next.text).toBe('/host/ok🙂')
    await writer.save(client, next)
    expect(commands[0]).toMatchObject({ changes: [{ change: { draft: saved } }] })
    expect(commands[1]).toMatchObject({ changes: [{ expected: saved, change: { draft: next } }] })
  })

  test('takes its baseline from the edit, never a refresh during debounce', async () => {
    const observed = { sessions: { task: draft('original') } }
    const writer = new ComposerDraftWriter(target, observed)
    observed.sessions.task = draft('remote')
    const { client, commands } = peer(['draftConflicts', 'draftConflicts'])
    expect(await writer.save(client, draft('local'))).toBe('conflict')
    expect(await writer.save(client, draft('continued'))).toBe('recovered')
    expect(commands[0]).toMatchObject({
      type: 'compareComposerDraftChanges',
      changes: [{ expected: draft('original'), change: { target, draft: draft('local') } }],
    })
    const [first, next] = commands
    if (first.type !== 'compareComposerDraftChanges' || next.type !== first.type) throw new Error()
    expect(next.changes[0].writeId).toBe(first.changes[0].writeId)
    expect(next.changes[0].change.draft).toEqual(draft('continued'))
  })

  test('refused writes surface errors and do not replay a stale deletion on revert', async () => {
    const { client, commands } = peer([new LauncherRpcError('refused')])
    const writer = new ComposerDraftWriter(target)
    const writes = new Map<string, Promise<void>>()
    await expect(queueDraftWrite(writes, 'task', async () => {
      await writer.save(client, draft('local'))
    })).rejects.toThrow('refused')
    expect(writer.failed).toBe(true)
    expect(await writer.save(client, empty)).toBe('unchanged')
    expect(writer.failed).toBe(false)
    expect(commands).toHaveLength(1)
    expect(writes.size).toBe(0)
  })

  test('a missing ACK can be corrected without taking ownership of intervening edits', async () => {
    const { client, commands } = peer([new Error('disconnected'), 'ack', 'ack'])
    const writer = new ComposerDraftWriter(target)
    await expect(writer.save(client, draft('local'))).rejects.toThrow('disconnected')
    expect(await writer.save(client, empty)).toBe('saved')
    expect(await writer.save(client, draft('next'))).toBe('saved')
    const edits = commands.map((command) => {
      if (command.type !== 'compareComposerDraftChanges') throw new Error()
      return command.changes[0]
    })
    expect(edits[1]).toEqual({
      expected: null, change: { target, draft: null }, writeId: edits[0].writeId,
    })
    expect(edits[2].writeId).not.toBe(edits[0].writeId)
  })

  test('legacy daemons still receive only changed keys', async () => {
    const { client, commands } = peer(['ack'], false)
    const writer = new ComposerDraftWriter(target)
    expect(await writer.save(client, draft('local'))).toBe('saved')
    expect(await writer.save(client, draft('local'))).toBe('unchanged')
    expect(commands).toEqual([{
      type: 'applyComposerDraftChanges', changes: [{ target, draft: draft('local') }],
    }])
  })

  test('legacy reconnect checks a lost write before undoing it', async () => {
    const { client, commands } = peer([
      new Error('disconnected'), { sessions: { task: draft('sent') } }, 'ack',
    ], false)
    const writer = new ComposerDraftWriter(target)
    await expect(writer.save(client, draft('sent'))).rejects.toThrow('disconnected')
    expect(await writer.save(client, empty)).toBe('saved')
    expect(commands.slice(1)).toEqual([
      { type: 'loadComposerDrafts' },
      { type: 'applyComposerDraftChanges', changes: [{ target, draft: null }] },
    ])
  })

  test('legacy reconnect refuses to erase an intervening edit', async () => {
    const { client, commands } = peer([
      new Error('disconnected'), { sessions: { task: draft('another author') } },
    ], false)
    const writer = new ComposerDraftWriter(target)
    await expect(writer.save(client, draft('sent'))).rejects.toThrow('disconnected')
    await expect(writer.save(client, empty)).rejects.toThrow('changed on another client')
    expect(commands.slice(1)).toEqual([{ type: 'loadComposerDrafts' }])
    expect(writer.failed).toBe(true)
  })

  test('restoring the same text waits for the pending clear before deduplication', async () => {
    const writes = new Map<string, Promise<void>>()
    const drafts: ComposerDrafts = { sessions: { task: { text: 'unsent' } } }
    let release!: () => void
    const pending = new Promise<void>((resolve) => { release = resolve })
    const clear = queueDraftWrite(writes, 'task', async () => {
      await pending
      setComposerDraft(drafts, target, {})
    })
    const restore = queueDraftWrite(writes, 'task', async () => {
      setComposerDraft(drafts, target, { text: 'unsent' })
    })
    await queueDraftWrite(writes, 'other', async () => {})
    expect(writes.size).toBe(1)
    release()
    await Promise.all([clear, restore])
    expect(writes.size).toBe(0)
    expect(drafts.sessions?.task?.text).toBe('unsent')
  })

  test('a failed send keeps edits and attachments entered during submission on its own key', () => {
    const latest = {
      'session:pending': draft('typed later'),
      'new:project': draft('second blank task'),
      'session:other': draft('unrelated'),
    }
    const restore = { type: 'restore' } as const
    const existing = mergeDeferredDraft(latest, {}, { type: 'session', sessionId: 'pending' }, draft('unsent'), restore)
    expect(existing.text).toBe('unsent\n\ntyped later')
    expect(existing.attachments.map((item) => item.name)).toEqual(['unsent', 'typed later'])
    const blank = mergeDeferredDraft(latest, {}, { type: 'newSession', projectId: 'project' }, draft('unsent'), restore)
    expect(blank.text).toBe('unsent\n\nsecond blank task')
    expect(blank.attachments.map((item) => item.name)).toEqual(['unsent', 'second blank task'])
    expect(latest['session:other']).toEqual(draft('unrelated'))
  })

  test('late completions append to the original key across saves and concurrent imports', () => {
    const cached = { sessions: { task: draft('already saved') } }
    const local = { 'session:other': draft('different task') }
    const append = { type: 'appendAttachments' } as const
    const first = mergeDeferredDraft(local, cached, target, draft('first file'), append)
    const second = mergeDeferredDraft({ ...local, 'session:task': first }, cached, target, draft('second file'), append)
    const restored = mergeDeferredDraft(
      { ...local, 'session:task': second }, cached, target, draft('unsent'), { type: 'restore' },
    )
    expect(restored.text).toBe('unsent\n\nalready saved')
    expect(restored.attachments.map((a) => a.name)).toEqual(['unsent', 'already saved', 'first file', 'second file'])
    expect(local['session:other']).toEqual(draft('different task'))
  })

  test('an ACK retires only the matching edit and a late pre-ACK read cannot undo it', async () => {
    const cache = new QueryClient()
    const queryKey = ['daemon', 'host', 'composer-drafts']
    const old = { sessions: { task: draft('old'), other: draft('unrelated') } }
    cache.setQueryData(queryKey, old)
    let release!: () => void
    const waiting = new Promise<void>((resolve) => { release = resolve })
    const read = cache.fetchQuery({
      queryKey,
      queryFn: async () => { await waiting; return old },
    }).catch(() => undefined)
    const saved = draft('new')
    const newer = { 'session:task': draft('typed during save') }
    await publishSavedDraft(cache, queryKey, target, saved)
    expect(releaseSavedDraft(newer, 'session:task', saved)).toBe(newer)
    expect(releaseSavedDraft({ 'session:task': saved }, 'session:task', saved)).toEqual({})
    release()
    await read
    expect(cache.getQueryData(queryKey)).toEqual({ sessions: { task: saved, other: draft('unrelated') } })
    const remote = { sessions: { task: draft('another device') } }
    await cache.fetchQuery({ queryKey, queryFn: async () => remote })
    expect(cache.getQueryData(queryKey)).toEqual(remote)
    cache.clear()
  })

  test('updates one key without replacing unrelated client drafts', () => {
    const drafts: ComposerDrafts = {
      sessions: { other: { text: 'from desktop' } },
    }
    const change = setComposerDraft(
      drafts,
      { type: 'newSession', projectId: 'launcher' },
      { text: 'from web' },
    )

    expect(change).toEqual({
      target: { type: 'newSession', projectId: 'launcher' },
      draft: { text: 'from web', attachments: [] },
    })
    expect(drafts.sessions?.other?.text).toBe('from desktop')
  })

  test('moves a new-task draft only when the destination is empty', () => {
    const drafts: ComposerDrafts = {
      new_sessions: {
        first: { text: 'carry me' },
        occupied: { text: 'keep me' },
      },
    }
    expect(moveComposerDraftToEmpty(
      drafts,
      { type: 'newSession', projectId: 'first' },
      { type: 'newSession', projectId: 'second' },
    )).toHaveLength(2)
    expect(composerDraftFor(drafts, { type: 'newSession', projectId: 'second' }).text)
      .toBe('carry me')

    expect(moveComposerDraftToEmpty(
      drafts,
      { type: 'newSession', projectId: 'second' },
      { type: 'newSession', projectId: 'occupied' },
    )).toEqual([])
    expect(composerDraftFor(drafts, { type: 'newSession', projectId: 'occupied' }).text)
      .toBe('keep me')
  })
})
