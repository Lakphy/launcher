import { editPaths, inlineLegacyPaths, resolvePendingPath, shiftTags, withoutPendingPaths } from '@launcher/client'
import type {
  ComposerDraft,
  ComposerDraftChange,
  ComposerDrafts,
  ComposerDraftTarget,
  MessageAttachment,
} from '@launcher/client'
import type { QueryClient } from '@tanstack/react-query'
export { ComposerDraftWriter } from '@launcher/client'

export type DraftInput = { text: string; attachments: MessageAttachment[] }
export type DeferredDraftEdit =
  | { type: 'appendAttachments' }
  | { type: 'restore' }
  | { type: 'resolvePath'; id: string }
  | { type: 'insertPaths'; start: number; end: number }

/** An upload or failed send can finish after more typing, navigation or
 * even a save. Resolve the original key against the latest local edit or,
 * after an acknowledgement, its current query cache entry. */
export function mergeDeferredDraft(
  local: Record<string, DraftInput>,
  cached: ComposerDrafts,
  target: ComposerDraftTarget,
  draft: DraftInput,
  edit: DeferredDraftEdit,
): DraftInput {
  const saved = local[composerDraftId(target)] ?? composerDraftFor(cached, target)
  const latest = { text: saved.text ?? '', attachments: saved.attachments ?? [] }
  if (edit.type === 'insertPaths') {
    const current = inlineLegacyPaths(latest)
    return editPaths(current, {
      start: Math.min(edit.start, current.text.length),
      end: Math.min(edit.end, current.text.length),
    }, '', draft.attachments)
  }
  if (edit.type === 'resolvePath') return resolvePendingPath(latest, edit.id, draft.attachments[0])
  if (edit.type === 'appendAttachments') {
    return { text: latest.text, attachments: [...latest.attachments, ...draft.attachments] }
  }
  return {
    text: [draft.text, latest.text].filter(Boolean).join('\n\n'),
    attachments: [...draft.attachments, ...shiftTags(latest.attachments, draft.text.length + (draft.text && latest.text ? 2 : 0))],
  }
}

/** Prevent a read started before the ACK from republishing the previous
 * draft once the editor's local override is removed. Refresh interrupted
 * reads so updates to unrelated keys are still observed. */
export async function publishSavedDraft(
  cache: QueryClient,
  queryKey: readonly string[],
  target: ComposerDraftTarget,
  draft: DraftInput,
) {
  const filter = { queryKey, exact: true }
  const fetching = cache.isFetching(filter) > 0
  if (fetching) await cache.cancelQueries(filter)
  const incomplete = cache.getQueryData(queryKey) === undefined
  cache.setQueryData<ComposerDrafts>(queryKey, (current) => {
    const next = structuredClone(current ?? {})
    setComposerDraft(next, target, draft)
    return next
  })
  if (fetching || incomplete) void cache.invalidateQueries(filter)
}

export function releaseSavedDraft(
  local: Record<string, DraftInput>,
  key: string,
  saved: DraftInput,
): Record<string, DraftInput> {
  if (local[key] !== saved) return local
  const remaining = { ...local }
  delete remaining[key]
  return remaining
}

export function composerDraftId(target: ComposerDraftTarget): string {
  return target.type === 'newSession'
    ? `new:${target.projectId}`
    : `session:${target.sessionId}`
}

// A slow clear may still be in flight when the original text is restored.
// Settle the queue after failures, but let the caller report the error.
export function queueDraftWrite(
  writes: Map<string, Promise<void>>,
  key: string,
  save: () => Promise<void>,
) {
  const previous = writes.get(key) ?? Promise.resolve()
  const write = previous.then(save)
  const settled = write.catch(() => {})
  writes.set(key, settled)
  return write.finally(() => {
    if (writes.get(key) === settled) writes.delete(key)
  })
}

export function composerDraftFor(
  drafts: ComposerDrafts,
  target: ComposerDraftTarget,
): ComposerDraft {
  const draft = target.type === 'newSession'
    ? drafts.new_sessions?.[target.projectId]
    : drafts.sessions?.[target.sessionId]
  return withoutPendingPaths({
    text: draft?.text ?? '',
    attachments: draft?.attachments ?? [],
  })
}

export function setComposerDraft(
  drafts: ComposerDrafts,
  target: ComposerDraftTarget,
  draft: ComposerDraft,
): ComposerDraftChange | null {
  const normalized = normalizeDraft(draft)
  const current = composerDraftFor(drafts, target)
  if (draftsEqual(current, normalized)) return null
  const entries = target.type === 'newSession'
    ? (drafts.new_sessions ??= {})
    : (drafts.sessions ??= {})
  const id = target.type === 'newSession' ? target.projectId : target.sessionId
  if (draftEmpty(normalized)) delete entries[id]
  else entries[id] = normalized
  return { target, draft: draftEmpty(normalized) ? null : normalized }
}

export function moveComposerDraftToEmpty(
  drafts: ComposerDrafts,
  source: ComposerDraftTarget,
  destination: ComposerDraftTarget,
): ComposerDraftChange[] {
  if (composerDraftId(source) === composerDraftId(destination)) return []
  const sourceDraft = composerDraftFor(drafts, source)
  if (draftEmpty(sourceDraft) || !draftEmpty(composerDraftFor(drafts, destination))) return []
  const changes: ComposerDraftChange[] = []
  const destinationChange = setComposerDraft(drafts, destination, sourceDraft)
  const sourceChange = setComposerDraft(drafts, source, { text: '', attachments: [] })
  if (destinationChange) changes.push(destinationChange)
  if (sourceChange) changes.push(sourceChange)
  return changes
}

function normalizeDraft(draft: ComposerDraft): ComposerDraft {
  return {
    text: draft.text ?? '',
    attachments: draft.attachments ?? [],
  }
}

function draftEmpty(draft: ComposerDraft): boolean {
  return !(draft.text?.length || draft.attachments?.length)
}

function draftsEqual(left: ComposerDraft, right: ComposerDraft): boolean {
  return left.text === right.text
    && JSON.stringify(left.attachments) === JSON.stringify(right.attachments)
}
