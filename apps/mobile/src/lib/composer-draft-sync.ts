import {
  ComposerDraftWriter,
  type ComposerDraft,
  type ComposerDraftAttachment,
  type ComposerDrafts,
  type ComposerDraftTarget,
  type LauncherClient,
} from '@launcher/client';

/**
 * Tracks whether the visible composer has a local edit that still needs to be
 * written to the daemon. Hydrating a daemon draft never touches this tracker,
 * which prevents a read-only mobile client from echoing stale text back after
 * another client submits and removes it.
 */
export class ComposerDraftSaveTracker {
  private editRevision = 0;
  private savedRevision = 0;

  get dirty(): boolean {
    return this.editRevision !== this.savedRevision;
  }

  get revision(): number {
    return this.editRevision;
  }

  canConsume(submitted: string, current: string | null, revision: number): boolean {
    return current === submitted && revision === this.editRevision;
  }

  markEdited(): number {
    return ++this.editRevision;
  }

  pendingRevision(): number | null {
    return this.dirty ? this.editRevision : null;
  }

  markSaved(revision: number): void {
    if (revision === this.editRevision) this.savedRevision = revision;
  }

  cleanRevision(): number | null {
    return this.dirty ? null : this.editRevision;
  }
}

/**
 * Serializes writes from one composer so its submit-time removal cannot be
 * overtaken by an older debounced save on the daemon's request workers.
 */
export class ComposerDraftWriteQueue {
  private tail: Promise<void> = Promise.resolve();
  private writers = new Map<string, ComposerDraftWriter>();
  private hiddenAttachments = new Map<string, ComposerDraftAttachment[]>();
  private queued = 0;

  constructor(private readonly newId: () => string = () => crypto.randomUUID()) {}

  get busy(): boolean {
    return this.queued !== 0;
  }

  /** Only a value actually installed in the composer may replace its baseline.
   * A refresh must not displace a local author editing a recovery copy. */
  hydrate(
    key: string,
    target: ComposerDraftTarget,
    drafts: ComposerDrafts,
  ): boolean {
    const writer = this.writers.get(key);
    if (this.busy || writer?.recovering || writer?.failed) return false;
    this.writers.set(key, new ComposerDraftWriter(target, drafts, this.newId));
    // Mobile New Task can only edit and submit text. Keep attachments from
    // the other clients under the original project even when clearing text.
    if (target.type === 'newSession') {
      const attachments = drafts.new_sessions?.[target.projectId]?.attachments;
      if (attachments?.length) this.hiddenAttachments.set(key, attachments);
      else this.hiddenAttachments.delete(key);
    }
    return true;
  }

  save(
    client: LauncherClient,
    key: string,
    target: ComposerDraftTarget,
    draft: ComposerDraft | null,
    onConflict: () => void,
  ): Promise<void> {
    // A composer edited before hydration only observed an empty key. Never
    // delete a remote draft it didn't see, including on immediate submission.
    const writer = this.writers.get(key) ?? new ComposerDraftWriter(target, undefined, this.newId);
    this.writers.set(key, writer);
    return this.enqueue(async () => {
      const attachments = this.hiddenAttachments.get(key);
      const value = attachments ? { ...draft, attachments } : draft;
      if (await writer.save(client, value) === 'conflict') onConflict();
    });
  }

  enqueue(write: () => Promise<void>): Promise<void> {
    this.queued += 1;
    const pending = this.tail.catch(() => {}).then(write).finally(() => { this.queued -= 1; });
    this.tail = pending;
    return pending;
  }
}

/** New Task stays mounted when switching hosts. Keep its editor, pending
 * writes and observed baselines together, scoped to the original profile. */
export class NewTaskDrafts {
  private readonly profiles = new Map<string | null, NewTaskDraft>();

  constructor(private readonly newId: () => string) {}

  forProfile(id: string | null): NewTaskDraft {
    let draft = this.profiles.get(id);
    if (!draft) {
      draft = {
        text: '',
        projectId: null,
        lastHydratedTarget: null,
        tracker: new ComposerDraftSaveTracker(),
        queue: new ComposerDraftWriteQueue(this.newId),
      };
      this.profiles.set(id, draft);
    }
    return draft;
  }
}

export interface NewTaskDraft {
  text: string;
  projectId: string | null;
  lastHydratedTarget: string | null;
  tracker: ComposerDraftSaveTracker;
  queue: ComposerDraftWriteQueue;
}
