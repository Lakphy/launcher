import { withoutPendingPaths, type PathDocument } from './path-tags'
import { LauncherRpcError, type LauncherClient } from './client'
import { hostFileOwner } from './host-files'
import type { ComposerDraft, ComposerDrafts, ComposerDraftTarget } from './generated'

/** Capture the author's baseline on first edit. A cache refetch from another
 * client during debounce is not permission to overwrite what it fetched. */
export class ComposerDraftWriter {
  private baseline: ComposerDraft
  private uncertain?: { writeId?: string, attempted: ComposerDraft }
  private recovery?: string
  private boundOwner?: string
  failed = false

  constructor(
    readonly target: ComposerDraftTarget,
    observed?: ComposerDrafts,
    private readonly newId: () => string = () => crypto.randomUUID(),
    owner?: string,
  ) {
    this.baseline = this.readDraft(observed)
    this.boundOwner = owner
  }

  private readDraft(drafts?: ComposerDrafts) {
    return normalizeDraft(this.target.type === 'newSession'
      ? drafts?.new_sessions?.[this.target.projectId]
      : drafts?.sessions?.[this.target.sessionId])
  }

  get recovering() {
    return this.recovery !== undefined
  }

  async save(client: LauncherClient, input: ComposerDraft | null) {
    const owner = hostFileOwner(client)
    if (this.boundOwner && this.boundOwner !== owner) {
      this.failed = true
      throw new Error('Draft writer belongs to a different host')
    }
    this.boundOwner ??= owner
    const next = withoutPendingPaths(normalizeDraft(input))
    if (!this.uncertain && draftsEqual(this.baseline, next)) {
      this.failed = false
      return 'unchanged'
    }
    const change = { target: this.target, draft: draftEmpty(next) ? null : next }
    let result: 'saved' | 'conflict' | 'recovered' = 'saved'
    this.failed = true
    const guarded = client.daemonInfo?.capabilities.includes('conditionalDrafts')
    if (!guarded && this.recovery) {
      throw new Error('Reconnect to a daemon that supports draft recovery')
    }
    // Older daemons cannot check a write receipt. Reconcile a lost reply
    // before retrying, including when we reconnected to a different version.
    if (this.uncertain && (!guarded || !this.uncertain.writeId)) {
      const response = await client.request({ type: 'loadComposerDrafts' })
      if (response.type !== 'composerDrafts') throw new Error('Invalid draft response')
      const current = this.readDraft(response.drafts)
      if (draftsEqual(current, next)) {
        this.baseline = next
        this.uncertain = undefined
        this.failed = false
        return 'saved'
      }
      if (!draftsEqual(current, this.baseline) && !draftsEqual(current, this.uncertain.attempted)) {
        throw new Error('Draft changed on another client')
      }
      this.baseline = current
      this.uncertain = undefined
    }
    if (guarded) {
      const writeId = this.uncertain?.writeId ?? this.recovery ?? this.newId()
      const expected = draftEmpty(this.baseline) ? null : this.baseline
      try {
        const response = await client.request({
          type: 'compareComposerDraftChanges', changes: [{ change, expected, writeId }],
        })
        if (response.type === 'draftConflicts') {
          result = this.recovery ? 'recovered' : 'conflict'
          this.recovery = change.draft ? writeId : undefined
        } else if (response.type === 'ack') {
          this.recovery = undefined
        } else {
          throw new Error('Invalid draft acknowledgement')
        }
      } catch (error) {
        // A disconnect can hide a committed edit. Only that write's receipt
        // may undo it, even if the editor has reverted to the baseline.
        if (!(error instanceof LauncherRpcError)) this.uncertain = { writeId, attempted: next }
        throw error
      }
    } else {
      try {
        const response = await client.request({ type: 'applyComposerDraftChanges', changes: [change] })
        if (response.type !== 'ack') throw new Error('Invalid draft acknowledgement')
      } catch (error) {
        if (!(error instanceof LauncherRpcError)) this.uncertain = { attempted: next }
        throw error
      }
    }
    this.uncertain = undefined
    this.baseline = next
    this.failed = false
    return result
  }
}

function normalizeDraft(draft?: ComposerDraft | null): PathDocument {
  return {
    text: draft?.text ?? '',
    attachments: draft?.attachments ?? [],
  }
}

function draftEmpty(draft: ComposerDraft): boolean {
  return !(draft.text?.length || draft.attachments?.length)
}

function draftsEqual(left: ComposerDraft, right: ComposerDraft): boolean {
  return left.text === right.text
    && JSON.stringify(left.attachments) === JSON.stringify(right.attachments)
}
