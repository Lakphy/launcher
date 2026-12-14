import type { CommitSnapshot } from '@launcher/client'

export type CommitAction = 'commit' | 'commitPush' | 'push'

export function commitTargetChanged(confirmed: CommitSnapshot, current: CommitSnapshot) {
  return confirmed.branch !== current.branch ||
    confirmed.push_destination !== current.push_destination
}

/** Legacy daemons and working-tree changes lack an atomic revision guard. */
export function commitPreviewMismatch(
  confirmed: CommitSnapshot,
  current: CommitSnapshot,
  action: CommitAction,
  includeUnstaged: boolean,
) {
  if (commitTargetChanged(confirmed, current) ||
      (confirmed.revision && confirmed.revision !== current.revision)) {
    return 'commit.target_changed'
  }
  if (action === 'push') return current.can_push ? null : 'commit.push_unavailable'
  if (confirmed.has_staged !== current.has_staged ||
      confirmed.staged_additions !== current.staged_additions ||
      confirmed.staged_deletions !== current.staged_deletions ||
      (includeUnstaged && (
        confirmed.has_unstaged !== current.has_unstaged ||
        confirmed.additions !== current.additions ||
        confirmed.deletions !== current.deletions
      ))) return 'commit.changes_changed'
  return null
}

export function commitControls(
  snapshot: CommitSnapshot | null,
  repository: string | null,
  includeUnstaged: boolean,
  pushOnly: boolean,
) {
  const review = repository !== null
  const include = !review && includeUnstaged
  const commit = !pushOnly && Boolean(snapshot?.has_staged || (include && snapshot?.has_unstaged))
  const destination = snapshot?.push_destination
  // Older ordinary workspace snapshots don't advertise a destination at all.
  const hasTarget = Boolean(destination || (!review && !snapshot?.revision))
  // A commit can create the first revision to push. A standalone push needs
  // an existing commit, and review actions must name a known destination.
  return {
    includeUnstaged: include,
    additions: include ? snapshot?.additions : snapshot?.staged_additions,
    deletions: include ? snapshot?.deletions : snapshot?.staged_deletions,
    destination,
    commit,
    commitPush: commit && hasTarget,
    push: Boolean(snapshot?.can_push && hasTarget && (!review || pushOnly)),
  }
}

export function commitSucceededBeforePush(action: CommitAction, cause: unknown) {
  const detail = cause instanceof Error ? cause.message : String(cause)
  return action === 'commitPush' && detail.includes('commit succeeded but push failed')
}

/** Avoid displaying raw Git errors, which can include a remote URL. */
export function commitFailure(action: CommitAction, cause: unknown) {
  const detail = cause instanceof Error ? cause.message : String(cause)
  if (detail.includes('Git target changed since inspection')) return 'commit.target_changed'
  if (commitSucceededBeforePush(action, cause)) return 'commit.push_failed_after_commit'
  if (detail.includes('Git operation already in progress')) return 'repositories.busy'
  if (detail.includes('Git changes changed since inspection')) return 'commit.changes_changed'
  if (detail.includes('there are no staged changes')) return 'commit.stage_first'
  if (detail.includes('selected repository')) return 'repositories.unavailable'
  if (detail.includes('timed out')) return 'repositories.timeout'
  return action === 'push' ? 'commit.push_failed' : 'commit.commit_failed'
}
