import type { LauncherClient } from './client'
import type { WorkspaceOperation } from './generated'
import { hostFileOwner } from './host-files'

export type EditorDraft = { revision: string; baseVersion: string; content: string }
type Change = { baseVersion: string; content: string | null }
type Snapshot = {
  available?: EditorDraft
  status: 'idle' | 'loading' | 'pending' | 'saved' | 'failed'
  error?: string
}

export function supportsEditorDrafts(client?: LauncherClient | null): client is LauncherClient {
  return !!client?.connected && client.daemonInfo?.capabilities.includes('editorDrafts') === true
}

async function draftRequest(client: LauncherClient, operation: WorkspaceOperation): Promise<EditorDraft | null> {
  if (!supportsEditorDrafts(client)) throw new Error('Update the daemon to share editor drafts.')
  const generation = client.generation
  const owner = hostFileOwner(client)
  const reply = await client.request({ type: 'workspace', operation })
  if (generation !== client.generation || owner !== hostFileOwner(client) || !client.connected) throw new Error('The draft connection changed.')
  if (reply.type !== 'workspace' || reply.result.type !== 'editorDraft') throw new Error('Invalid draft response.')
  const { revision, content, base_version } = reply.result
  if (content === null && revision === null) return null
  if (!revision || !base_version || content === null) throw new Error('Incomplete draft response.')
  return { revision, content, baseVersion: base_version }
}

export function readEditorDraft(client: LauncherClient, root: string, path: string) {
  return draftRequest(client, { type: 'readEditorDraft', root, relative_path: path })
}

export async function putEditorDraft(
  client: LauncherClient, root: string, path: string, expectedRevision: string | null,
  baseVersion: string, content: string | null,
) {
  if (!baseVersion || (content === null && !expectedRevision)) throw new Error('A draft version is required.')
  const saved = await draftRequest(client, {
    type: 'putEditorDraft', root, relative_path: path, expected_revision: expectedRevision,
    base_version: baseVersion, content,
  })
  if ((content === null) !== (saved === null)) throw new Error('Draft update was not confirmed.')
  return saved
}

/**
 * One ordered, debounced writer per editor. A remote draft found while
 * opening the file belongs to its author until explicitly adopted or removed.
 * A stale revision stops this writer without dropping the user's local text.
 */
export class EditorDraftSync {
  readonly generation: number
  readonly owner: string
  private listeners = new Set<() => void>()
  private state: Snapshot = { status: 'idle' }
  private owned: EditorDraft | null = null
  private pending?: Change
  private latest?: Change
  private timer?: ReturnType<typeof setTimeout>
  private running?: Promise<void>
  private started = false

  constructor(readonly client: LauncherClient, readonly root: string, readonly path: string) {
    this.generation = client.generation
    this.owner = hostFileOwner(client)
  }

  getSnapshot = () => this.state

  subscribe = (listener: () => void) => {
    this.listeners.add(listener)
    return () => { this.listeners.delete(listener) }
  }

  private publish(next: Snapshot) {
    this.state = next
    for (const listener of this.listeners) listener()
  }

  private fail = (error: unknown) => {
    this.publish({ status: 'failed', error: error instanceof Error ? error.message : String(error) })
  }

  private current() {
    return this.client.connected && this.client.generation === this.generation && hostFileOwner(this.client) === this.owner
  }

  start = () => {
    if (this.started || !this.current()) return
    this.started = true
    this.publish({ status: 'loading' })
    this.running = readEditorDraft(this.client, this.root, this.path).then((draft) => {
      if (draft && this.latest?.content === draft.content && this.latest.baseVersion === draft.baseVersion) {
        this.owned = draft
      }
      this.publish(draft && !this.owned ? { status: 'idle', available: draft } : { status: 'idle' })
    }).catch(this.fail).finally(this.next)
  }

  retry = () => {
    if (this.running || this.state.status !== 'failed') return
    this.started = false
    this.owned = null
    this.start()
  }

  restore = () => {
    const draft = this.state.available
    if (!draft || !this.current() || this.latest?.content != null) return
    this.owned = draft
    this.latest = draft
    this.pending = undefined
    this.publish({ status: 'saved' })
    return draft
  }

  discardAvailable = () => {
    const draft = this.state.available
    if (!draft || !this.current()) return
    this.owned = draft
    this.publish({ status: 'idle' })
    this.schedule(this.latest?.content != null ? this.latest.content : null,
      this.latest?.baseVersion ?? draft.baseVersion)
    void this.flush()
  }

  schedule(content: string | null, baseVersion: string) {
    this.latest = this.pending = { content, baseVersion }
    clearTimeout(this.timer)
    this.timer = setTimeout(() => { void this.flush() }, 650)
    if (!this.state.available && this.state.status !== 'failed' && this.state.status !== 'pending') {
      this.publish({ status: 'pending' })
    }
  }

  saved(content: string, version: string) {
    // Edits made during a write belong to the newly acknowledged disk version.
    const next = this.latest?.content
    this.schedule(next != null && next !== content ? next : null, version)
    return this.flush()
  }

  discardLocal() {
    if (this.latest) this.schedule(null, this.latest.baseVersion)
    return this.flush()
  }

  private next = () => {
    this.running = undefined
    if (!this.timer && this.pending && !this.state.available && this.state.status !== 'failed') {
      void this.flush()
    }
  }

  flush = async () => {
    clearTimeout(this.timer)
    this.timer = undefined
    if (!this.started) this.start()
    if (this.running) {
      await this.running
      if (this.running) await this.running
      return
    }
    if (!this.pending || this.state.available || this.state.status === 'failed') return
    if (!this.current()) {
      this.fail(new Error('Reconnect to sync your draft.'))
      return
    }
    const change = this.pending
    this.pending = undefined
    if (change.content === null && !this.owned) {
      this.publish({ status: 'idle' })
      return
    }
    if (this.owned && this.owned.content === change.content && this.owned.baseVersion === change.baseVersion) {
      this.publish({ status: 'saved' })
      return
    }
    this.running = putEditorDraft(this.client, this.root, this.path, this.owned?.revision ?? null,
      change.baseVersion, change.content).then((saved) => {
        this.owned = saved
        this.publish({ status: this.pending ? 'pending' : saved ? 'saved' : 'idle' })
      }).catch((error) => {
        this.pending ??= change
        this.fail(error)
      }).finally(this.next)
    await this.running
  }
}
