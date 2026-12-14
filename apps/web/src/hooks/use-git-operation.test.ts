import type { LauncherClient } from '@launcher/client'
import { QueryClient } from '@tanstack/react-query'
import { expect, test, vi } from 'vitest'
import { daemonKeys } from '@/lib/daemon-api'
import { invalidateGitQueries, runGitOperation } from './use-git-operation'

test('overlapping writes cannot run twice on the same checkout and failure releases it', async () => {
  const a = {} as LauncherClient
  const b = {} as LauncherClient
  let release!: () => void
  const first = runGitOperation(a, '/a', () => new Promise<void>((resolve) => { release = resolve }))
  const write = vi.fn(async () => 'ok')
  await expect(runGitOperation(a, '/a', write)).rejects.toThrow('in progress')
  expect(write).not.toHaveBeenCalled()
  await expect(runGitOperation(a, '/b', write)).resolves.toBe('ok')
  await expect(runGitOperation(b, '/a', write)).resolves.toBe('ok')
  release()
  await first
  await expect(runGitOperation(a, '/a', async () => { throw new Error('rejected') })).rejects.toThrow('rejected')
  await expect(runGitOperation(a, '/a', write)).resolves.toBe('ok')
})

test('staging refreshes all review sources in this workspace, pull also refreshes disk data', async () => {
  const client = new QueryClient()
  const git = [
    daemonKeys.workspaceRepositories('host', '/p'),
    daemonKeys.workspace('host', '/p'),
    daemonKeys.workspaceDiff('host', '/p', 'uncommitted', '/p/nested'),
    daemonKeys.workspaceDiff('host', '/p', 'staged', '/p'),
  ]
  const files = [
    daemonKeys.workspaceTree('host', '/p', ['src']),
    daemonKeys.workspaceFile('host', '/p', 'a'),
    daemonKeys.composerFiles('host', '/p'),
    daemonKeys.slashCommands('host', 'codex', '/p', null),
  ]
  const other = [
    daemonKeys.workspaceRepositories('other', '/p'),
    daemonKeys.workspaceDiff('host', '/another', 'staged'),
    daemonKeys.slashCommands('host', 'codex', '/another', null),
  ]
  for (const key of [...git, ...files, ...other]) client.setQueryData(key, 1)
  await invalidateGitQueries(client, 'host', '/p')
  for (const key of git) expect(client.getQueryState(key)?.isInvalidated).toBe(true)
  for (const key of [...files, ...other]) expect(client.getQueryState(key)?.isInvalidated).toBe(false)
  await invalidateGitQueries(client, 'host', '/p', true)
  for (const key of files) expect(client.getQueryState(key)?.isInvalidated).toBe(true)
  for (const key of other) expect(client.getQueryState(key)?.isInvalidated).toBe(false)
  client.clear()
})

test('changing a child checkout invalidates its container and subdirectory tasks on the same daemon', async () => {
  const cache = new QueryClient()
  const root = '/project/child'
  const cwd = '/project/child/src'
  cache.setQueryData(daemonKeys.workspaceRepositories('host', '/project'), {
    entries: [{ root, status: null }],
  })
  cache.setQueryData(daemonKeys.workspace('host', cwd), { repository: root })
  const keys = ['/project', root, cwd].map((path) => daemonKeys.workspaceDiff('host', path, 'staged', root))
  for (const key of keys) cache.setQueryData(key, {})
  const other = daemonKeys.workspaceDiff('host', '/project/other', 'staged')
  cache.setQueryData(other, {})
  await invalidateGitQueries(cache, 'host', '/project', false, root)
  for (const key of keys) expect(cache.getQueryState(key)?.isInvalidated).toBe(true)
  expect(cache.getQueryState(other)?.isInvalidated).toBe(false)
  cache.clear()
})
