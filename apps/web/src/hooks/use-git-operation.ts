import type { BranchSnapshot, LauncherClient } from '@launcher/client'
import type { QueryClient } from '@tanstack/react-query'
import { useLayoutEffect, useSyncExternalStore } from 'react'
import { daemonKeys, type WorkspaceRepositories } from '@/lib/daemon-api'
import { containsWorkspace } from '@/lib/git-review'

// A second tab or a fast double click can reach the handler before React has
// rendered the disabled state. Acquire the checkout synchronously.
const active = new WeakMap<LauncherClient, Set<string>>()
const listeners = new Set<() => void>()

function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}

// Editors in different sessions can refer to the same checkout. Share only
// paths between them, without publishing editor contents on each keystroke.
const unsaved = new WeakMap<LauncherClient, Set<readonly string[]>>()

export function useRegisterEdits(
  client: LauncherClient | null,
  edits: ReadonlyMap<string, { cwd: string }>,
) {
  const names = Array.from(edits, ([path, edit]) => `${edit.cwd.replace(/\/+$/, '')}/${path}`).join('\0')
  useLayoutEffect(() => {
    if (!client || !names) return
    const files = names.split('\0')
    const buffers = unsaved.get(client) ?? new Set<readonly string[]>()
    unsaved.set(client, buffers)
    buffers.add(files)
    const unregister = client.service?.registerSaveGuard(() => false)
    for (const listener of listeners) listener()
    return () => {
      buffers.delete(files)
      unregister?.()
      for (const listener of listeners) listener()
    }
  }, [client, names])
}

export function useUnsavedFiles(client: LauncherClient | null, root?: string | null) {
  return useSyncExternalStore(subscribe, () => {
    const buffers = client && unsaved.get(client)
    if (!root || !buffers) return false
    for (const files of buffers) {
      if (files.some((file) => containsWorkspace(root, file))) return true
    }
    return false
  })
}

export async function runGitOperation<T>(
  client: LauncherClient | null | undefined,
  root: string | null | undefined,
  action: () => Promise<T>,
): Promise<T> {
  if (!client || !root) throw new Error('Git workspace unavailable')
  const roots = active.get(client) ?? new Set<string>()
  if (roots.has(root)) throw new Error('Git operation already in progress')
  active.set(client, roots)
  roots.add(root)
  try {
    for (const listener of listeners) listener()
    return await action()
  } finally {
    roots.delete(root)
    for (const listener of listeners) listener()
  }
}

export function useGitOperation(
  client: LauncherClient | null | undefined,
  root: string | null | undefined,
) {
  const busy = useSyncExternalStore(subscribe, () => !!(client && root && active.get(client)?.has(root)))
  return { busy, run: <T>(action: () => Promise<T>) => runGitOperation(client, root, action) }
}

export async function invalidateGitQueries(
  queryClient: QueryClient,
  address: string,
  cwd: string,
  filesChanged = false,
  repository?: string | null,
) {
  // One checkout can be opened as a standalone project, a subdirectory of
  // a task, or a child in a multi-repository review.
  const root = repository ?? queryClient.getQueryData<BranchSnapshot | null>(
    daemonKeys.workspace(address, cwd),
  )?.repository ?? cwd
  const workspaces = new Set([cwd, root])
  for (const [key, snapshot] of queryClient.getQueriesData<BranchSnapshot | null>({
    queryKey: ['daemon', address, 'workspace'],
  })) {
    if (typeof key[3] === 'string' && snapshot?.repository === root) workspaces.add(key[3])
  }
  for (const [key, snapshot] of queryClient.getQueriesData<WorkspaceRepositories | null>({
    queryKey: ['daemon', address, 'workspace-repositories'],
  })) {
    if (typeof key[3] === 'string' && snapshot?.entries?.some((entry) => entry.root === root)) {
      workspaces.add(key[3])
    }
  }
  const keys = Array.from(workspaces).flatMap((path) => [
    daemonKeys.workspaceRepositories(address, path),
    daemonKeys.workspace(address, path),
    daemonKeys.workspaceDiffRoot(address, path),
    ...(filesChanged ? [
      daemonKeys.workspaceTree(address, path, []),
      ['daemon', address, 'workspace-file', path],
      daemonKeys.composerFiles(address, path),
      daemonKeys.workspaceCommands(address, path),
    ] : []),
  ])
  await Promise.all(keys.map(async (queryKey) => {
    await queryClient.cancelQueries({ queryKey })
    await queryClient.invalidateQueries({ queryKey })
  }))
}
