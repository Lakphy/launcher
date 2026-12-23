import type { DiscardScope, Repository, RepoStatus, ReviewDiffData, ReviewDiffSource } from '@launcher/client'
import { mergeReviewDiffFiles, type ReviewDiffFileShape } from './right-panel-state'

function directory(path: string) {
  return path.replace(/\/+$/, '') + '/'
}

export function containsWorkspace(root: string, cwd: string) {
  return directory(cwd).startsWith(directory(root))
}

export function repositoryLabel(cwd: string, root: string) {
  const prefix = directory(cwd)
  if (root.startsWith(prefix) && root.length > prefix.length) return root.slice(prefix.length)
  return root.split('/').filter(Boolean).at(-1) ?? root
}

export function reviewRepository(
  entries: readonly Repository[],
  cwd: string,
  selected: string | undefined,
) {
  if (selected) return entries.find((row) => row.root === selected)
  return entries.find((row) => containsWorkspace(row.root, cwd))
    ?? entries.find((row) => row.status)
    ?? entries[0]
}

// The workspace command may include unstaged files, so never use it as a
// fallback while a checkout is loading, missing, or explicitly targeted.
export function reviewCommitTarget(
  entries: readonly Repository[] | null | undefined,
  workspaceRoot: string | undefined,
  selected: string | undefined,
  requested: string | undefined,
): { repository?: string } | undefined {
  if (entries === null) {
    // A branch-only daemon can still commit the workspace after Compare.
    if (workspaceRoot && !requested && (!selected || selected === workspaceRoot)) return {}
    return undefined
  }
  const target = selected ?? workspaceRoot
  const row = entries?.find((entry) => entry.root === target)
  if (!row?.status || (requested && requested !== row.root)) return undefined
  return { repository: row.root }
}

export function pullBlockedReason(status: RepoStatus | null, unsaved: boolean) {
  if (!status) return 'repositories.unavailable'
  if (unsaved) return 'repositories.save_first'
  if (!status.upstream) return 'repositories.upstream_required'
  if (status.uncommitted > 0) return 'repositories.clean_required'
  return null
}

export function syncFailure(cause: unknown) {
  // Git diagnostics can contain a remote URL or credentials.
  const message = cause instanceof Error ? cause.message : ''
  if (message.includes('Git operation already in progress')) return 'repositories.busy'
  if (message.includes('requires a clean working tree')) return 'repositories.clean_required'
  if (message.includes('requires a remote upstream')) return 'repositories.upstream_required'
  if (message.includes('cannot fast-forward')) return 'repositories.diverged'
  if (message.includes('operation timed out')) return 'repositories.timeout'
  if (message.includes('repository unavailable')) return 'repositories.unavailable'
  return 'repositories.sync_failed'
}

export function reviewDiscardScope(source: ReviewDiffSource): DiscardScope | null {
  if (source === 'uncommitted' || source === 'staged') return 'all'
  if (source === 'unstaged') return 'unstaged'
  return null
}

export function reviewFiles(parsed: readonly ReviewDiffFileShape[], data?: ReviewDiffData) {
  if (!data) return []
  const files = mergeReviewDiffFiles(parsed, data.numstat)
  const combined = data.source === 'uncommitted'
  const staged = new Set(combined ? data.stagedPaths : [])
  const unstaged = new Set(combined ? data.unstagedPaths : [])
  const discardable = reviewDiscardScope(data.source) !== null
  // A change in the working tree can exactly cancel an indexed change. There
  // is then no HEAD-to-worktree patch, but both actions are still valid.
  if (combined) {
    const paths = new Set(files.map((file) => file.path))
    for (const path of [...staged, ...unstaged]) {
      if (paths.has(path)) continue
      paths.add(path)
      files.push({ id: `index:${path}`, path, status: 'M' })
    }
  }
  return files.map((file) => {
    const safe = !file.path.includes('\uFFFD')
    const canStage = safe && (data.source === 'unstaged' || unstaged.has(file.path))
    const canUnstage = safe && (data.source === 'staged' || staged.has(file.path))
    return {
      ...file,
      canStage,
      canUnstage,
      canDiscard: safe && discardable && (canStage || canUnstage),
    }
  })
}
