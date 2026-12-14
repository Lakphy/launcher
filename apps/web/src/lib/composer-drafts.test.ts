import { describe, expect, test } from 'vitest'
import type { ComposerDrafts } from '@launcher/client'
import {
  composerDraftFor,
  moveComposerDraftToEmpty,
  queueDraftWrite,
  restorePausedDraft,
  setComposerDraft,
} from './composer-drafts'

const draft = (text: string) => ({
  text, attachments: [{ path: text, mention: text, name: text, is_image: false, is_dir: false }],
})

describe('composer drafts', () => {
  test('restoring the same text waits for the pending clear before deduplication', async () => {
    const writes = new Map<string, Promise<void>>()
    const drafts: ComposerDrafts = { sessions: { task: { text: 'unsent' } } }
    const target = { type: 'session', sessionId: 'task' } as const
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

  test('a paused send keeps edits and attachments entered during preflight on its own key', () => {
    const latest = {
      'session:pending': draft('typed later'),
      'new:project': draft('second blank task'),
      'session:other': draft('unrelated'),
    }
    const existing = restorePausedDraft(latest, { type: 'session', sessionId: 'pending' }, 'pending', draft('unsent'))
    expect(existing.text).toBe('unsent\n\ntyped later')
    expect(existing.attachments.map((item) => item.name)).toEqual(['unsent', 'typed later'])
    const blank = restorePausedDraft(latest, { type: 'newSession', projectId: 'project' }, 'pending', draft('unsent'))
    expect(blank.text).toBe('unsent\n\ntyped later\n\nsecond blank task')
    expect(blank.attachments.map((item) => item.name)).toEqual(['unsent', 'typed later', 'second blank task'])
    expect(latest['session:other']).toEqual(draft('unrelated'))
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
