import { hasPendingPath, withoutPendingPaths } from '@launcher/client';
import type {
  ComposerDraft,
  ComposerDraftAttachment,
  ComposerDrafts,
  ComposerDraftTarget,
  LauncherClient,
} from '@launcher/client';
import * as Crypto from 'expo-crypto';
import { useCallback, useEffect, useRef, useState } from 'react';

import { useComposerDraftRefreshRevision } from './use-composer-draft-refresh';
import {
  ComposerDraftSaveTracker,
  ComposerDraftWriteQueue,
  type NewTaskDraft,
} from '@/lib/composer-draft-sync';
import { loadComposerDrafts } from '@/lib/daemon-api';
import { useDaemon } from '@/lib/daemon-context';

export interface SynchronizedComposerDraft {
  text: string;
  attachments: ComposerDraftAttachment[];
}

interface SyncedComposerDraftOptions {
  newTask?: NewTaskDraft;
  target: ComposerDraftTarget | null;
  text: string;
  submitting: boolean;
  attachments?: ComposerDraftAttachment[];
  onHydrate: (draft: SynchronizedComposerDraft) => void;
  onError: (message: string) => void;
  /** Preserve the visible New Task prompt when its project changes. */
  carryAcrossTargets?: boolean;
  /** Existing-session composers stay mounted across navigation less reliably,
   * so flush a real local edit when their component is destroyed. */
  flushOnUnmount?: boolean;
}

interface SyncedComposerDraft {
  markEdited: () => void;
  removeSubmittedDraft: () => boolean;
}

/**
 * Synchronizes one mobile composer with the daemon without treating hydration
 * as an edit. Clean drafts refresh on screen/app activation; unsaved local
 * edits win until written, and all writes from this composer remain ordered.
 */
export function useSyncedComposerDraft({
  newTask,
  target,
  text,
  submitting,
  attachments,
  onHydrate,
  onError,
  carryAcrossTargets = false,
  flushOnUnmount = false,
}: SyncedComposerDraftOptions): SyncedComposerDraft {
  const daemon = useDaemon();
  const refreshRevision = useComposerDraftRefreshRevision();
  const [hydratedTarget, setHydratedTarget] = useState<string | null>(null);
  const lastHydratedTarget = useRef(newTask?.lastHydratedTarget ?? null);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const trackerRef = useRef<ComposerDraftSaveTracker | null>(newTask?.tracker ?? null);
  if (!trackerRef.current) trackerRef.current = new ComposerDraftSaveTracker();
  const tracker = trackerRef.current;
  const queueRef = useRef<ComposerDraftWriteQueue | null>(newTask?.queue ?? null);
  if (!queueRef.current) queueRef.current = new ComposerDraftWriteQueue(Crypto.randomUUID);
  const queue = queueRef.current;
  useEffect(() => daemon.client?.service?.registerSaveGuard(
    () => !tracker.dirty && !queue.busy && timer.current === null && !hasPendingPath(valueRef.current.attachments),
  ), [daemon.client, queue, tracker]);

  const targetKey = composerDraftTargetKey(daemon.activeProfile?.id ?? null, target);
  const targetKeyRef = useRef(targetKey);
  targetKeyRef.current = targetKey;
  const targetRef = useRef(target);
  targetRef.current = target;
  const clientRef = useRef(daemon.client);
  clientRef.current = daemon.client;
  const valueRef = useRef<SynchronizedComposerDraft>({ text, attachments: attachments ?? [] });
  valueRef.current = { text, attachments: attachments ?? [] };
  const hydrateRef = useRef(onHydrate);
  hydrateRef.current = onHydrate;
  const submittingRef = useRef(submitting);
  submittingRef.current = submitting;
  const errorRef = useRef(onError);
  errorRef.current = onError;

  const save = useCallback((
    client: LauncherClient,
    key: string,
    destination: ComposerDraftTarget,
    draft: ComposerDraft | null,
    revision: number,
  ) => {
    void queue.save(client, key, destination, draft, () => {
      errorRef.current('A newer draft was kept. Conflicting unsent text is in draft-recovery/ on the daemon host.');
    }).then(() => tracker.markSaved(revision)).catch((cause) => {
      errorRef.current(cause instanceof Error ? cause.message : String(cause));
    });
  }, [queue, tracker]);

  useEffect(() => {
    const client = daemon.client;
    const activeTarget = targetRef.current;
    if (
      refreshRevision === null
      || !client
      || daemon.phase !== 'connected'
      || !targetKey
      || !activeTarget
    ) return;

    const authoritative = lastHydratedTarget.current === targetKey;
    if (
      carryAcrossTargets
      && lastHydratedTarget.current
      && lastHydratedTarget.current !== targetKey
      && hasDraftContent(valueRef.current)
    ) {
      tracker.markEdited();
    }
    const cleanAtStart = tracker.cleanRevision();
    setHydratedTarget(null);
    let cancelled = false;
    void loadComposerDrafts(client)
      .then((drafts) => {
        if (cancelled || targetKeyRef.current !== targetKey || clientRef.current !== client) return;
        if (
          cleanAtStart !== null
          && cleanAtStart === tracker.cleanRevision()
          && !submittingRef.current
          && !hasPendingPath(valueRef.current.attachments)
          && (authoritative || !hasDraftContent(valueRef.current))
          && queue.hydrate(targetKey, activeTarget, drafts)
        ) {
          const synchronized = normalizeDraft(draftForTarget(drafts, activeTarget));
          valueRef.current = synchronized;
          hydrateRef.current(synchronized);
        }
      })
      .catch(() => {})
      .finally(() => {
        if (!cancelled && targetKeyRef.current === targetKey && clientRef.current === client) {
          lastHydratedTarget.current = targetKey;
          if (newTask) newTask.lastHydratedTarget = targetKey;
          setHydratedTarget(targetKey);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [
    carryAcrossTargets,
    daemon.client,
    daemon.phase,
    newTask,
    queue,
    refreshRevision,
    targetKey,
    tracker,
  ]);

  useEffect(() => {
    const client = daemon.client;
    const activeTarget = targetRef.current;
    const saveRevision = tracker.pendingRevision();
    if (
      !client
      || daemon.phase !== 'connected'
      || !targetKey
      || !activeTarget
      || hydratedTarget !== targetKey
      || saveRevision === null
    ) return;

    if (timer.current) clearTimeout(timer.current);
    const snapshot = valueRef.current;
    const pendingTimer = setTimeout(() => {
      if (timer.current === pendingTimer) timer.current = null;
      if (tracker.pendingRevision() === saveRevision) {
        save(client, targetKey, activeTarget, draftPayload(snapshot), saveRevision);
      }
    }, 800);
    timer.current = pendingTimer;
    return () => {
      clearTimeout(pendingTimer);
      if (timer.current === pendingTimer) timer.current = null;
    };
  }, [
    attachments,
    daemon.client,
    daemon.phase,
    hydratedTarget,
    save,
    targetKey,
    text,
    tracker,
  ]);

  useEffect(() => () => {
    if (!flushOnUnmount) return;
    if (timer.current) clearTimeout(timer.current);
    const client = clientRef.current;
    const activeTarget = targetRef.current;
    const key = targetKeyRef.current;
    const saveRevision = tracker.pendingRevision();
    if (!client?.connected || !activeTarget || !key || saveRevision === null) return;
    save(client, key, activeTarget, draftPayload(valueRef.current), saveRevision);
  }, [flushOnUnmount, save, tracker]);

  const markEdited = useCallback(() => {
    tracker.markEdited();
  }, [tracker]);

  // The submit handler retains this render's client, destination and edit
  // revision across its await. A later screen or edit must never be cleared.
  const submittedRevision = tracker.revision;
  const removeSubmittedDraft = useCallback(() => {
    const client = daemon.client;
    if (!mounted.current || !client || clientRef.current !== client || !target || !targetKey ||
        !tracker.canConsume(targetKey, targetKeyRef.current, submittedRevision)) return false;
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
    valueRef.current = { text: '', attachments: [] };
    const revision = tracker.markEdited();
    save(client, targetKey, target, null, revision);
    return true;
  }, [daemon.client, target, targetKey, submittedRevision, save, tracker]);

  return { markEdited, removeSubmittedDraft };
}

function composerDraftTargetKey(
  profileId: string | null,
  target: ComposerDraftTarget | null,
): string | null {
  if (!target) return null;
  const owner = profileId ?? 'daemon';
  return target.type === 'session'
    ? `${owner}:session:${target.sessionId}`
    : `${owner}:newSession:${target.projectId}`;
}

function draftForTarget(
  drafts: ComposerDrafts,
  target: ComposerDraftTarget,
): ComposerDraft | undefined {
  return target.type === 'session'
    ? drafts.sessions?.[target.sessionId]
    : drafts.new_sessions?.[target.projectId];
}

function normalizeDraft(draft: ComposerDraft | undefined): SynchronizedComposerDraft {
  return withoutPendingPaths({
    text: draft?.text ?? '',
    attachments: draft?.attachments ?? [],
  });
}

function hasDraftContent(draft: SynchronizedComposerDraft): boolean {
  return Boolean(draft.text.trim() || draft.attachments.length);
}

function draftPayload(draft: SynchronizedComposerDraft): ComposerDraft | null {
  if (!hasDraftContent(draft)) return null;
  return {
    text: draft.text,
    ...(draft.attachments.length ? { attachments: draft.attachments } : {}),
  };
}
